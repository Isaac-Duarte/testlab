use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use lab_core::{
    CloneSpec, ConsoleProtocol, CuaProvider, DisplayGeometry, ExecOutput, GuestActRequest,
    GuestActStep, GuestProvider, KeyChordStep, MachineOpsProvider, MouseButton, MouseInputEvent,
    MouseStep, NodeCapacity, Provider, ProviderKind, Resources, SettleOptions, SnapshotProvider,
};
use lab_node_proto::{ConsoleDialer, NodeHooks, NodeMetricsProbe, WelcomeInfo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::*;
use crate::node::NodeConfig;
use crate::node::metrics::HostMetrics;
use crate::node::runner::{SupervisedRun, TartCli};

/// Minimal 2-method [`TartCli`] fake for unit-testing [`LocalTartProvider`] through real
/// [`RealTartRunner`] metadata sidecars, VirtioFS staging, and ADR-0003 ownership guards.
struct StubTartCli {
    data_dir: PathBuf,
    guest_ip: Mutex<Option<String>>,
    running_vms: Mutex<Vec<String>>,
    cached_oci: Vec<String>,
    next_vnc_addr: Mutex<Option<SocketAddr>>,
    fallback_screenshot: Vec<u8>,
}

impl StubTartCli {
    fn new(data_dir: PathBuf) -> Self {
        let mut fallback = Vec::from(lab_core::png::PNG_MAGIC);
        fallback.extend_from_slice(b"stub-png");
        Self {
            data_dir,
            guest_ip: Mutex::new(Some("192.168.64.5".into())),
            running_vms: Mutex::new(vec!["tl-mac-1".into()]),
            cached_oci: vec!["ghcr.io/cirruslabs/macos-sequoia-base:latest".into()],
            next_vnc_addr: Mutex::new(None),
            fallback_screenshot: fallback,
        }
    }

    fn is_running(&self, name: &str) -> bool {
        self.running_vms.lock().unwrap().iter().any(|v| v == name)
    }

    fn staging_file(&self, vm: &str, guest_share_path: &str) -> PathBuf {
        let fname = Path::new(guest_share_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap();
        self.data_dir.join("xfer").join(vm).join(fname)
    }
}

#[async_trait]
impl TartCli for StubTartCli {
    async fn run(
        &self,
        args: &[String],
        _stdin_bytes: Option<&[u8]>,
        _max_stdout_bytes: usize,
        _timeout: Duration,
    ) -> Result<(ExecOutput, bool), RpcError> {
        let ok = |stdout: String| {
            Ok((
                ExecOutput {
                    exit_code: 0,
                    stdout,
                    stderr: String::new(),
                },
                false,
            ))
        };
        match args.first().map(String::as_str) {
            Some("list") => {
                let mut rows = Vec::new();
                for img in &self.cached_oci {
                    rows.push(serde_json::json!({
                        "Source": "oci", "Name": img, "Disk": 50, "Size": 18,
                        "State": "stopped", "Running": false
                    }));
                }
                for vm in ["tl-mac-1", "personal-dev-vm", "tl-foreign"] {
                    let running = self.is_running(vm);
                    rows.push(serde_json::json!({
                        "Source": "local", "Name": vm, "Disk": 50, "Size": 1,
                        "State": if running { "running" } else { "stopped" },
                        "Running": running
                    }));
                }
                ok(serde_json::to_string(&rows).unwrap())
            }
            Some("get") => {
                let vm = args.get(1).map_or("", String::as_str);
                let running = self.is_running(vm);
                ok(serde_json::json!({
                    "CPU": 4, "Memory": 8192, "Disk": 50, "Size": "1.0",
                    "Display": "1440x900", "Running": running,
                    "State": if running { "running" } else { "stopped" }, "OS": "macos"
                })
                .to_string())
            }
            Some("ip") => ok(self.guest_ip.lock().unwrap().clone().unwrap_or_default()),
            Some("stop") => {
                if let Some(vm) = args.last() {
                    self.running_vms.lock().unwrap().retain(|v| v != vm);
                }
                ok(String::new())
            }
            Some("exec") => {
                let vm = args.get(1).map_or("", String::as_str);
                let prog = args.get(2).map_or("", String::as_str);
                if prog == "/usr/bin/true" {
                    return ok(String::new());
                }
                if prog == "/usr/sbin/screencapture" {
                    let host_file = self.staging_file(vm, args.last().unwrap());
                    tokio::fs::write(&host_file, &self.fallback_screenshot)
                        .await
                        .unwrap();
                    return ok(String::new());
                }
                if prog == "/bin/sh" && args.get(3).map(String::as_str) == Some("-c") {
                    let script = args.get(4).map_or("", String::as_str);
                    if script.contains("if [ -f \"$1\" ]") {
                        let staged = self.staging_file(vm, &args[6]);
                        assert!(staged.exists(), "push_file must stage into VirtioFS dir");
                        return ok(String::new());
                    }
                    if script.contains("if [ -d \"$2\" ]") {
                        let staged = self.staging_file(vm, &args[8]);
                        tokio::fs::write(&staged, b"pulled-data").await.unwrap();
                        return ok(String::new());
                    }
                }
                ok(format!("ran {prog}"))
            }
            _ => ok(String::new()),
        }
    }

    async fn spawn_supervised(
        &self,
        backend_ref: &str,
        _args: &[String],
    ) -> Result<SupervisedRun, RpcError> {
        let mut running = self.running_vms.lock().unwrap();
        if !running.iter().any(|v| v == backend_ref) {
            running.push(backend_ref.to_owned());
        }
        let addr = self
            .next_vnc_addr
            .lock()
            .unwrap()
            .unwrap_or_else(|| "127.0.0.1:59001".parse().unwrap());
        let (_tx, exit_rx) = watch::channel(false);
        Ok(SupervisedRun {
            vnc_addr: addr,
            vnc_password: "vncpass".into(),
            kill_tx: None,
            exit_rx,
        })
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
            ..NodeCapacity::default()
        }
    }
}

/// Seed ownership metadata sidecars so `tl-mac-1` is `Ours`, `tl-foreign` is `Foreign`, and
/// `personal-dev-vm` has no sidecar (`Unmanaged`).
fn make_test_runner(tmp: &Path, owner_instance: &str) -> (Arc<StubTartCli>, Arc<RealTartRunner>) {
    let data_dir = tmp.join("data");
    let meta_dir = data_dir.join("meta");
    std::fs::create_dir_all(&meta_dir).unwrap();
    for (vm, inst) in [("tl-mac-1", owner_instance), ("tl-foreign", "inst-other")] {
        std::fs::write(
            meta_dir.join(format!("{vm}.json")),
            format!(
                r#"{{"instance_id":"{inst}","oci_image":null,"created_at":"2026-01-01T00:00:00Z"}}"#
            ),
        )
        .unwrap();
    }
    let cli = Arc::new(StubTartCli::new(data_dir.clone()));
    let cfg = NodeConfig {
        data_dir,
        ..NodeConfig::default()
    };
    let runner =
        Arc::new(RealTartRunner::with_cli(&cfg, cli.clone()).with_tart_home(tmp.join("tart-home")));
    (cli, runner)
}

type FrameGenerator = Arc<dyn Fn(usize, u16, u16) -> Vec<u8> + Send + Sync>;

/// Reusable loopback RFB 3.8 mock server with VNC DES auth, event recording, deterministic client
/// disconnect notification, and `AbortHandle` cleanup on `Drop`.
struct MockRfbServer {
    addr: SocketAddr,
    recorded_keys: Arc<Mutex<Vec<(bool, u32)>>>,
    recorded_ptrs: Arc<Mutex<Vec<(u8, u16, u16)>>>,
    closed_rx: watch::Receiver<usize>,
    accept_task: tokio::task::AbortHandle,
}

impl MockRfbServer {
    async fn start(
        width: u16,
        height: u16,
        password: &'static str,
        frame_fn: FrameGenerator,
    ) -> Self {
        use lab_rfb::RFB_VERSION_3_8;
        use lab_rfb::auth::vnc_des_encrypt_challenge;
        use lab_rfb::frame::PixelFormat;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded_keys = Arc::new(Mutex::new(Vec::new()));
        let recorded_ptrs = Arc::new(Mutex::new(Vec::new()));
        let (closed_tx, closed_rx) = watch::channel(0usize);
        let frame_idx = Arc::new(AtomicUsize::new(0));

        let rk = recorded_keys.clone();
        let rp = recorded_ptrs.clone();

        let accept_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let rk = rk.clone();
                let rp = rp.clone();
                let closed_tx = closed_tx.clone();
                let fi = frame_idx.clone();
                let fgen = frame_fn.clone();
                tokio::spawn(async move {
                    let run = async {
                        s.write_all(RFB_VERSION_3_8).await.ok()?;
                        let mut cver = [0u8; 12];
                        s.read_exact(&mut cver).await.ok()?;
                        s.write_all(&[1, 2]).await.ok()?;
                        if s.read_u8().await.ok()? != 2 {
                            return None;
                        }
                        let challenge = [0x42u8; 16];
                        s.write_all(&challenge).await.ok()?;
                        let mut resp = [0u8; 16];
                        s.read_exact(&mut resp).await.ok()?;
                        if resp != vnc_des_encrypt_challenge(password.as_bytes(), &challenge) {
                            let _ = s.write_all(&1u32.to_be_bytes()).await;
                            return None;
                        }
                        s.write_all(&0u32.to_be_bytes()).await.ok()?;
                        s.read_u8().await.ok()?;

                        let mut init = Vec::new();
                        init.extend_from_slice(&width.to_be_bytes());
                        init.extend_from_slice(&height.to_be_bytes());
                        init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
                        init.extend_from_slice(&3u32.to_be_bytes());
                        init.extend_from_slice(b"mac");
                        s.write_all(&init).await.ok()?;

                        while let Ok(msg) = s.read_u8().await {
                            match msg {
                                0 => {
                                    let mut b = [0u8; 19];
                                    s.read_exact(&mut b).await.ok()?;
                                }
                                2 => {
                                    let _ = s.read_u8().await.ok()?;
                                    let n = s.read_u16().await.ok()?;
                                    let mut b = vec![0u8; usize::from(n) * 4];
                                    s.read_exact(&mut b).await.ok()?;
                                }
                                3 => {
                                    let mut req = [0u8; 9];
                                    s.read_exact(&mut req).await.ok()?;
                                    let n = fi.fetch_add(1, Ordering::Relaxed);
                                    let mut out = vec![0u8, 0u8];
                                    out.extend_from_slice(&1u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&width.to_be_bytes());
                                    out.extend_from_slice(&height.to_be_bytes());
                                    out.extend_from_slice(&0i32.to_be_bytes());
                                    out.extend_from_slice(&fgen(n, width, height));
                                    s.write_all(&out).await.ok()?;
                                }
                                4 => {
                                    let mut b = [0u8; 7];
                                    s.read_exact(&mut b).await.ok()?;
                                    let ks = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                                    rk.lock().unwrap().push((b[0] != 0, ks));
                                }
                                5 => {
                                    let mut b = [0u8; 5];
                                    s.read_exact(&mut b).await.ok()?;
                                    let x = u16::from_be_bytes([b[1], b[2]]);
                                    let y = u16::from_be_bytes([b[3], b[4]]);
                                    rp.lock().unwrap().push((b[0], x, y));
                                }
                                _ => break,
                            }
                        }
                        Some(())
                    };
                    let _ = run.await;
                    closed_tx.send_modify(|c| *c += 1);
                });
            }
        })
        .abort_handle();

        Self {
            addr,
            recorded_keys,
            recorded_ptrs,
            closed_rx,
            accept_task,
        }
    }

    async fn wait_client_closed(&self) {
        let mut rx = self.closed_rx.clone();
        tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|&c| c >= 1))
            .await
            .expect("RFB mock server should observe client disconnect promptly")
            .unwrap();
    }
}

impl Drop for MockRfbServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

#[tokio::test]
async fn local_provider_enforces_welcome_gate_and_delegates_ops() {
    let tmp = tempfile::tempdir().unwrap();
    let (cli, runner) = make_test_runner(tmp.path(), "inst-mac");
    cli.running_vms.lock().unwrap().clear();

    let provider = Arc::new(LocalTartProvider::new(runner.clone(), 1));
    let metrics = Arc::new(MacNodeMetricsProbe::new(
        runner,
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
    assert_eq!(vms.len(), 2);
    assert!(vms.iter().any(|v| v.backend_ref == "tl-mac-1"));
    assert!(vms.iter().any(|v| v.backend_ref == "personal-dev-vm"));

    provider.start("tl-mac-1").await.unwrap();
    assert_eq!(provider.effective_max_vms(), 2);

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

    // Metrics probe merges server memory reserve floor and clamps max_vms in a single tart list.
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
    assert!(caps.domain_stats);
    assert!(!caps.live_snapshots);
    assert!(!caps.net_slow_tc);
}

#[tokio::test]
async fn console_dialer_verifies_ownership_and_blocks_ssrf() {
    let tmp = tempfile::tempdir().unwrap();
    let (cli, runner) = make_test_runner(tmp.path(), "inst-owner");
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
    runner.set_test_vnc(
        "tl-mac-1",
        Some("10.0.0.5:5900".parse().unwrap()),
        "vncpass",
    );
    let err = dialer
        .dial_console("tl-mac-1", ConsoleProtocol::Vnc)
        .await
        .unwrap_err();
    assert!(err.message.contains("non-loopback"), "{}", err.message);

    // Disallowed SSH metadata, loopback, link-local, and IPv4-mapped IPv6 IPs are all refused.
    for bad_ip in [
        "127.0.0.1",
        "169.254.169.254",
        "0.0.0.0",
        "fe80::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "::ffff:0.0.0.0",
    ] {
        *cli.guest_ip.lock().unwrap() = Some(bad_ip.into());
        let err = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Ssh)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            lab_node_proto::RpcErrorCode::Invalid,
            "expected Invalid for guest IP {bad_ip}: {err:?}"
        );
        assert!(
            err.message.contains("disallowed"),
            "{bad_ip}: {}",
            err.message
        );
        // consoles() must also omit disallowed SSH IPs.
        let eps = provider.consoles("tl-mac-1").await.unwrap();
        assert!(
            !eps.iter().any(|e| e.protocol == ConsoleProtocol::Ssh),
            "consoles() must omit disallowed SSH IP {bad_ip}: {eps:?}"
        );
    }

    // Unsupported protocol refused.
    let err = dialer
        .dial_console("tl-mac-1", ConsoleProtocol::Rdp)
        .await
        .unwrap_err();
    assert_eq!(err.code, lab_node_proto::RpcErrorCode::Unsupported);

    // Authoritative loopback VNC listener connects cleanly.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    runner.set_test_vnc("tl-mac-1", Some(addr), "vncpass");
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
    use lab_rfb::button_mask;
    use lab_rfb::keysym::x11;

    let tmp = tempfile::tempdir().unwrap();
    let (cli, runner) = make_test_runner(tmp.path(), "inst-owner");
    let provider =
        Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 2, "inst-owner").unwrap());

    // Without active VNC, screenshot falls back to runner.screenshot() (real O_NOFOLLOW + PNG_MAGIC check).
    assert_eq!(
        provider.screenshot("tl-mac-1").await.unwrap(),
        cli.fallback_screenshot
    );

    // Foreign VM is rejected as Forbidden before RFB or fallback.
    assert_eq!(
        provider.screenshot("tl-foreign").await.unwrap_err().code(),
        "forbidden"
    );
    assert_eq!(
        provider
            .send_key("tl-foreign", &[code::ENTER])
            .await
            .unwrap_err()
            .code(),
        "forbidden"
    );

    // Non-loopback VNC endpoint is rejected by screenshot and input (zero-SSRF).
    runner.set_test_vnc(
        "tl-mac-1",
        Some("10.0.0.5:5900".parse().unwrap()),
        "vncpass",
    );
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
    let server = MockRfbServer::start(
        400,
        200,
        "vncpass",
        Arc::new(|_, w, h| vec![0x7fu8; usize::from(w) * usize::from(h) * 4]),
    )
    .await;
    runner.set_test_vnc("tl-mac-1", Some(server.addr), "vncpass");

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
        .send_mouse_sequence(
            "tl-mac-1",
            &[MouseStep::new(
                vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
                None,
            )],
        )
        .await
        .unwrap();
    provider
        .send_mouse_sequence(
            "tl-mac-1",
            &[MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                }],
                None,
            )],
        )
        .await
        .unwrap();
    provider
        .send_mouse_sequence(
            "tl-mac-1",
            &[MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                }],
                None,
            )],
        )
        .await
        .unwrap();

    // Right-click sequence via Provider::send_mouse_sequence.
    let rx = scale_to_tablet(20, 400).unwrap();
    let ry = scale_to_tablet(30, 200).unwrap();
    provider
        .send_mouse_sequence(
            "tl-mac-1",
            &[MouseStep::new(
                vec![
                    MouseInputEvent::AbsMove { x: rx, y: ry },
                    MouseInputEvent::Button {
                        button: MouseButton::Right,
                        down: true,
                    },
                    MouseInputEvent::Button {
                        button: MouseButton::Right,
                        down: false,
                    },
                ],
                None,
            )],
        )
        .await
        .unwrap();

    // Stopping invalidates cached RFB session cleanly (wait deterministically for server EOF).
    provider.stop("tl-mac-1", false).await.unwrap();
    server.wait_client_closed().await;

    assert_eq!(
        *server.recorded_keys.lock().unwrap(),
        vec![
            (true, x11::SUPER_L),
            (true, u32::from(b'v')),
            (false, u32::from(b'v')),
            (false, x11::SUPER_L),
        ]
    );
    assert_eq!(
        *server.recorded_ptrs.lock().unwrap(),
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
    use lab_core::keymap::code;
    use lab_core::{CropRegion, KeyAction};
    use lab_rfb::button_mask;
    use lab_rfb::keysym::x11;

    let tmp = tempfile::tempdir().unwrap();
    let (_cli, runner) = make_test_runner(tmp.path(), "inst-owner");
    let provider =
        Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 2, "inst-owner").unwrap());

    // Frame 0 (pre-action): dark gray; subsequent frames: bright 10x5 box at (5..15, 4..9).
    let server = MockRfbServer::start(
        40,
        20,
        "vncpass",
        Arc::new(|n, w, h| {
            let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
            for y in 0..h {
                for x in 0..w {
                    let bright = n >= 1 && (5..15).contains(&x) && (4..9).contains(&y);
                    let v = if bright { 240u8 } else { 20u8 };
                    pixels.extend_from_slice(&[v, v, v, 0xff]);
                }
            }
            pixels
        }),
    )
    .await;
    runner.set_test_vnc("tl-mac-1", Some(server.addr), "vncpass");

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
    server.wait_client_closed().await;

    assert_eq!(
        *server.recorded_keys.lock().unwrap(),
        vec![
            (true, x11::CONTROL_L),
            (false, x11::CONTROL_L),
            (true, x11::RETURN),
            (false, x11::RETURN),
        ]
    );
    let ptrs = server.recorded_ptrs.lock().unwrap();
    assert!(
        ptrs.iter()
            .any(|&(mask, _, _)| mask == button_mask::WHEEL_RIGHT)
    );
    assert!(
        ptrs.iter()
            .any(|&(mask, x, y)| mask == button_mask::LEFT && x == 10 && y == 6)
    );
}

#[tokio::test]
async fn adr0003_ownership_guard_blocks_unmanaged_and_foreign_vms_with_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let (_cli, runner) = make_test_runner(tmp.path(), "inst-owner");
    let provider = Arc::new(LocalTartProvider::with_instance_id(runner, 2, "inst-owner").unwrap());

    let local_src = tmp.path().join("in.txt");
    tokio::fs::write(&local_src, b"secret").await.unwrap();
    let local_dst = tmp.path().join("out.txt");
    let res = Resources {
        vcpus: 4,
        memory_mib: 8192,
        disk_gib: 64,
    };
    let noop = |_: f32| {};

    // Read operations: permitted on Unmanaged, Forbidden on Foreign.
    assert!(provider.state("personal-dev-vm").await.is_ok());
    assert!(provider.snapshots("personal-dev-vm").await.is_ok());
    assert!(provider.ip_address("personal-dev-vm").await.is_ok());
    assert!(provider.guest_ping("personal-dev-vm").await.is_ok());

    for (label, res) in [
        ("state", provider.state("tl-foreign").await.err()),
        ("snapshots", provider.snapshots("tl-foreign").await.err()),
        ("ip_address", provider.ip_address("tl-foreign").await.err()),
        ("guest_ping", provider.guest_ping("tl-foreign").await.err()),
    ] {
        assert_eq!(res.unwrap().code(), "forbidden", "{label} tl-foreign");
    }

    // Mutating, interactive, and destructive operations MUST return Forbidden for BOTH
    // Tart deliberately omits ArchiveProvider and NetworkProvider (never inherits remove_exported -> delete).
    assert!(provider.as_archive().is_none());
    assert!(provider.as_network().is_none());

    // Unmanaged and Foreign VMs.
    for vm in ["personal-dev-vm", "tl-foreign"] {
        assert_eq!(provider.delete(vm).await.unwrap_err().code(), "forbidden");
        assert_eq!(provider.start(vm).await.unwrap_err().code(), "forbidden");
        assert_eq!(
            provider.stop(vm, true).await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(
            provider.hibernate(vm).await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(provider.reboot(vm).await.unwrap_err().code(), "forbidden");
        assert_eq!(
            provider.snapshot(vm, "s1", "d").await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(
            provider.revert(vm, "s1").await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(
            provider.delete_snapshot(vm, "s1").await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(provider.consoles(vm).await.unwrap_err().code(), "forbidden");
        assert_eq!(
            provider
                .exec(vm, "/bin/echo", &[], None)
                .await
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            provider
                .push_file(vm, &local_src, "/tmp/x")
                .await
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            provider
                .pull_file(vm, "/tmp/x", &local_dst)
                .await
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            provider.resize(vm, &res).await.unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(
            provider
                .clone_machine(
                    &CloneSpec {
                        source_backend_ref: vm.into(),
                        target_backend_name: "tl-copy".into(),
                        snapshot: None,
                        resources: None,
                        network: None,
                    },
                    &noop,
                )
                .await
                .unwrap_err()
                .code(),
            "forbidden"
        );
        assert_eq!(
            provider.screenshot(vm).await.unwrap_err().code(),
            "forbidden"
        );
    }
}

#[tokio::test]
async fn domain_stats_reports_owned_running_vms_and_host_disk_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let (_cli, runner) = make_test_runner(tmp.path(), "inst-owner");

    // Populate a VM disk directory under the test tart_home so disk_used_bytes is measured via stat blocks.
    let vm_dir = tmp.path().join("tart-home").join("vms").join("tl-mac-1");
    std::fs::create_dir_all(&vm_dir).unwrap();
    std::fs::write(vm_dir.join("disk.img"), vec![0xAAu8; 64 * 1024]).unwrap();

    // Unbound provider refuses domain_stats per ADR-0003 gating.
    let gated = LocalTartProvider::new(runner.clone(), 1);
    assert_eq!(gated.domain_stats().await.unwrap_err().code(), "conflict");

    let provider = LocalTartProvider::with_instance_id(runner, 1, "inst-owner").unwrap();
    let stats = provider.domain_stats().await.unwrap();
    assert_eq!(stats.len(), 1);
    let sample = &stats["tl-mac-1"];
    assert_eq!(sample.vcpus, 4);
    assert_eq!(sample.memory_total_mib, 8192);
    assert!(
        sample.disk_used_bytes.unwrap_or(0) >= 64 * 1024,
        "expected >= 64 KiB disk usage, got {:?}",
        sample.disk_used_bytes
    );
}
