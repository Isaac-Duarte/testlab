use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use lab_core::{
    CloneSpec, ConsoleProtocol, CreateSpec, DiscoveredMachine, DisplayGeometry, ExecOutput,
    GuestActRequest, GuestActStep, KeyChordStep, MachineState, MouseInputEvent, MouseStep,
    NodeCapacity, OsFamily, Ownership, Provider, ProviderKind, Resources, SettleOptions, Snapshot,
};
use lab_node::client::{ConsoleDialer, NodeHooks, NodeMetricsProbe, WelcomeInfo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::*;
use crate::ConsoleInfo;
use crate::node::metrics::HostMetrics;
use crate::node::runner::TartRunner;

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
    async fn list(&self, labd_instance_id: &str) -> Result<Vec<DiscoveredMachine>, TartRpcError> {
        if labd_instance_id != self.owned_instance {
            return Ok(Vec::new());
        }
        Ok(vec![
            DiscoveredMachine {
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
            },
            DiscoveredMachine {
                backend_ref: "personal-dev-vm".into(),
                state: MachineState::Stopped,
                resources: Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 50,
                },
                os_hint: Some(OsFamily::MacOs),
                managed: false,
                ownership: Ownership::Unmanaged,
                disk_used_bytes: Some(2048),
            },
        ])
    }

    async fn vm_ownership(
        &self,
        backend_ref: &str,
        labd_instance_id: &str,
    ) -> Result<crate::node::VmOwnership, TartRpcError> {
        match backend_ref {
            "tl-mac-1" if labd_instance_id == self.owned_instance => {
                Ok(crate::node::VmOwnership::Ours)
            }
            "tl-mac-1" => Ok(crate::node::VmOwnership::Foreign {
                instance_id: self.owned_instance.clone(),
            }),
            "personal-dev-vm" => Ok(crate::node::VmOwnership::Unmanaged),
            _ => Ok(crate::node::VmOwnership::Foreign {
                instance_id: "inst-foreign".into(),
            }),
        }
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

    async fn delete_snapshot(&self, _backend_ref: &str, _name: &str) -> Result<(), TartRpcError> {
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

    async fn resize(&self, _backend_ref: &str, _resources: &Resources) -> Result<(), TartRpcError> {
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
    assert_eq!(vms.len(), 2);
    assert!(vms.iter().any(|v| v.backend_ref == "tl-mac-1"));
    assert!(vms.iter().any(|v| v.backend_ref == "personal-dev-vm"));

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
        *runner.guest_ip.lock().unwrap() = Some(bad_ip.into());
        let err = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Ssh)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            lab_node::RpcErrorCode::Invalid,
            "expected Invalid for guest IP {bad_ip}: {err:?}"
        );
        assert!(
            err.message.contains("disallowed"),
            "{bad_ip}: {}",
            err.message
        );
    }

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

#[tokio::test]
async fn adr0003_ownership_guard_blocks_unmanaged_and_foreign_vms_with_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeTartRunner::new(tmp.path().join("xfer"), "inst-owner"));
    let provider =
        Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 2, "inst-owner").unwrap());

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

    assert_eq!(
        provider.state("tl-foreign").await.unwrap_err().code(),
        "forbidden"
    );
    assert_eq!(
        provider.snapshots("tl-foreign").await.unwrap_err().code(),
        "forbidden"
    );
    assert_eq!(
        provider.ip_address("tl-foreign").await.unwrap_err().code(),
        "forbidden"
    );
    assert_eq!(
        provider.guest_ping("tl-foreign").await.unwrap_err().code(),
        "forbidden"
    );

    // Mutating, interactive, and destructive operations MUST return Forbidden for BOTH
    // Unmanaged and Foreign VMs.
    for vm in ["personal-dev-vm", "tl-foreign"] {
        assert_eq!(
            provider.delete(vm).await.unwrap_err().code(),
            "forbidden",
            "delete {vm}"
        );
        assert_eq!(
            provider.start(vm).await.unwrap_err().code(),
            "forbidden",
            "start {vm}"
        );
        assert_eq!(
            provider.stop(vm, true).await.unwrap_err().code(),
            "forbidden",
            "stop {vm}"
        );
        assert_eq!(
            provider.hibernate(vm).await.unwrap_err().code(),
            "forbidden",
            "hibernate {vm}"
        );
        assert_eq!(
            provider.discard_saved_state(vm).await.unwrap_err().code(),
            "forbidden",
            "discard_saved_state {vm}"
        );
        assert_eq!(
            provider.reboot(vm).await.unwrap_err().code(),
            "forbidden",
            "reboot {vm}"
        );
        assert_eq!(
            provider.snapshot(vm, "s1", "d").await.unwrap_err().code(),
            "forbidden",
            "snapshot {vm}"
        );
        assert_eq!(
            provider.revert(vm, "s1").await.unwrap_err().code(),
            "forbidden",
            "revert {vm}"
        );
        assert_eq!(
            provider.delete_snapshot(vm, "s1").await.unwrap_err().code(),
            "forbidden",
            "delete_snapshot {vm}"
        );
        assert_eq!(
            provider.consoles(vm).await.unwrap_err().code(),
            "forbidden",
            "consoles {vm}"
        );
        assert_eq!(
            provider
                .exec(vm, "/bin/echo", &[], None)
                .await
                .unwrap_err()
                .code(),
            "forbidden",
            "exec {vm}"
        );
        assert_eq!(
            provider
                .push_file(vm, &local_src, "/tmp/x")
                .await
                .unwrap_err()
                .code(),
            "forbidden",
            "push_file {vm}"
        );
        assert_eq!(
            provider
                .pull_file(vm, "/tmp/x", &local_dst)
                .await
                .unwrap_err()
                .code(),
            "forbidden",
            "pull_file {vm}"
        );
        assert_eq!(
            provider.resize(vm, &res).await.unwrap_err().code(),
            "forbidden",
            "resize {vm}"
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
            "forbidden",
            "clone_machine {vm}"
        );
        assert_eq!(
            provider.screenshot(vm).await.unwrap_err().code(),
            "forbidden",
            "screenshot {vm}"
        );
    }
}
