mod common;

use std::time::Duration;

use lab_core::{
    ConsoleProtocol, ConsoleScope, CreateSpec, CuaProvider, GuestProvider, LabError,
    MachineOpsProvider, MachineState, NodeStatus, OsFamily, Ownership, Provider, ProviderKind,
    Resources, SnapshotProvider,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use common::spawn_connected_pair;

fn make_spec(name: &str) -> CreateSpec {
    CreateSpec {
        backend_name: name.into(),
        os: OsFamily::MacOs,
        os_variant: "macos-26".into(),
        resources: Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 50,
        },
        base_image: Some("ghcr.io/cirruslabs/macos-tahoe-base:latest".into()),
        install_media: Vec::new(),
        network: "shared".into(),
        hardware: lab_core::MachineHardwareConfig::default(),
    }
}

#[tokio::test]
async fn full_lifecycle_snapshots_and_capacity_over_ws_tunnel() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;

    assert_eq!(p.kind(), ProviderKind::Tart);

    // NodeInfo reflects handshake details and clamped max_vms.
    let info = harness.hub.node_info();
    assert_eq!(info.status, NodeStatus::Online);
    assert_eq!(info.name, "Test MacBook");
    assert_eq!(info.capacity.as_ref().unwrap().max_vms, 1);

    // Create two VMs (neither started yet).
    let vm1 = p.create(&make_spec("tl-alice-tahoe-1")).await.unwrap();
    let vm2 = p.create(&make_spec("tl-alice-tahoe-2")).await.unwrap();
    assert_eq!(vm1, "tl-alice-tahoe-1");

    // List filters out other labd instances' VMs, keeps Ours and Unmanaged.
    let listed = p.list().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|m| m.backend_ref == vm1 && m.ownership == Ownership::Ours)
    );
    assert!(
        listed
            .iter()
            .any(|m| m.backend_ref == "personal-dev-vm" && m.ownership == Ownership::Unmanaged)
    );
    assert!(!listed.iter().any(|m| m.backend_ref == "tl-other-mac-9999"));

    // Offline APFS snapshot while stopped works cleanly.
    p.snapshot(&vm1, "clean", "before agent install")
        .await
        .unwrap();
    let snaps = p.snapshots(&vm1).await.unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].name, "clean");

    // Start VM1 succeeds; starting VM2 hits max_vms=1 capacity limit.
    p.start(&vm1).await.unwrap();
    assert_eq!(p.state(&vm1).await.unwrap(), MachineState::Running);
    let cap_err = p.start(&vm2).await.unwrap_err();
    assert!(
        matches!(cap_err, LabError::Capacity { .. }),
        "got {cap_err:?}"
    );

    // Live snapshot while running returns LabError::Unsupported.
    let live_snap = p.snapshot(&vm1, "live", "should fail").await.unwrap_err();
    assert!(
        matches!(live_snap, LabError::Unsupported { .. }),
        "got {live_snap:?}"
    );

    // Guest operations: IP, ping, exec, reboot.
    assert_eq!(
        p.ip_address(&vm1).await.unwrap().as_deref(),
        Some("192.168.64.12")
    );
    assert!(p.guest_ping(&vm1).await.unwrap());
    let exec_out = p
        .exec(
            &vm1,
            "/usr/bin/sw_vers",
            &["-productVersion".into()],
            Some(Duration::from_secs(10)),
        )
        .await
        .unwrap();
    assert_eq!(exec_out.exit_code, 0);
    assert!(exec_out.stdout.contains("sw_vers"));
    p.reboot(&vm1).await.unwrap();

    // Loopback RFB 3.8 screenshot, keyboard, and mouse injection work over the WSS tunnel.
    let caps = harness.hub.node_info().capabilities;
    assert!(caps.send_key, "Tart node must advertise send_key");
    assert!(caps.send_mouse, "Tart node must advertise send_mouse");

    let png = p.screenshot(&vm1).await.unwrap();
    assert_eq!(lab_core::mouse::png_dimensions(&png), Some((4, 2)));
    p.send_key(&vm1, &[28]).await.unwrap();
    p.send_mouse_sequence(
        &vm1,
        &[lab_core::MouseStep::new(
            vec![
                lab_core::MouseInputEvent::AbsMove {
                    x: 16_384,
                    y: 16_384,
                },
                lab_core::MouseInputEvent::Button {
                    button: lab_core::MouseButton::Left,
                    down: true,
                },
                lab_core::MouseInputEvent::Button {
                    button: lab_core::MouseButton::Left,
                    down: false,
                },
            ],
            None,
        )],
    )
    .await
    .unwrap();

    // Resize rejected while running, succeeds once stopped.
    assert!(
        p.resize(
            &vm1,
            &Resources {
                vcpus: 6,
                memory_mib: 12_288,
                disk_gib: 64
            }
        )
        .await
        .is_err()
    );
    p.stop(&vm1, false).await.unwrap();
    assert_eq!(p.state(&vm1).await.unwrap(), MachineState::Stopped);
    p.resize(
        &vm1,
        &Resources {
            vcpus: 6,
            memory_mib: 12_288,
            disk_gib: 64,
        },
    )
    .await
    .unwrap();

    // Revert and delete snapshot while stopped.
    p.revert(&vm1, "clean").await.unwrap();
    p.delete_snapshot(&vm1, "clean").await.unwrap();
    assert!(p.snapshots(&vm1).await.unwrap().is_empty());

    // Delete both VMs.
    p.delete(&vm1).await.unwrap();
    p.delete(&vm2).await.unwrap();
    assert!(matches!(
        p.state(&vm1).await,
        Err(LabError::NotFound { .. })
    ));

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn vnc_bridge_relays_tcp_bidirectionally_and_is_single_accept() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;

    let vm = p.create(&make_spec("tl-alice-vnc")).await.unwrap();
    p.start(&vm).await.unwrap();

    // consoles() returns logical endpoints without eagerly binding a bridge port.
    let endpoints = p.consoles(&vm).await.unwrap();
    let ep = endpoints
        .iter()
        .find(|e| e.protocol == ConsoleProtocol::Vnc)
        .expect("expected logical VNC console endpoint");
    assert_eq!(ep.scope, ConsoleScope::HostLoopback);
    assert_eq!(ep.password.as_deref(), Some("mock-vnc-passphrase"));

    // Lazily bind a single-accept loopback TcpBridge right before connecting as `guacd`.
    let bridge_port = p
        .bind_console_bridge(&vm, ep.protocol, Duration::from_secs(10))
        .await
        .unwrap();
    assert_ne!(bridge_port, 0);

    // Connect as `guacd` would and verify RFB banner + bidirectional echo across the WS tunnel.
    let mut guacd = TcpStream::connect(("127.0.0.1", bridge_port))
        .await
        .unwrap();
    let mut banner = [0u8; 12];
    guacd.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"RFB 003.008\n");

    let payload = b"client-rfb-handshake-and-key-events";
    guacd.write_all(payload).await.unwrap();
    let mut echoed = vec![0u8; payload.len()];
    guacd.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, payload);

    // Single-accept listener must have been dropped right after `guacd` attached.
    let second = TcpStream::connect(("127.0.0.1", bridge_port)).await;
    assert!(
        second.is_err(),
        "VNC bridge should reject a second TCP client"
    );

    drop(guacd);
    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn binary_stream_push_and_pull_file_preserves_multichunk_payload() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;
    let vm = p.create(&make_spec("tl-alice-xfer")).await.unwrap();
    p.start(&vm).await.unwrap();

    // 200 KiB deterministic payload (> 3 binary chunks at 64 KiB each).
    let expected: Vec<u8> = (0..200 * 1024)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let tmp = TempDir::new().unwrap();
    let src_file = tmp.path().join("cuagent.pkg");
    tokio::fs::write(&src_file, &expected).await.unwrap();

    let pushed = p
        .push_file(&vm, &src_file, "/tmp/cuagent.pkg")
        .await
        .unwrap();
    assert_eq!(pushed, expected.len() as u64);
    assert_eq!(
        harness
            .cli
            .guest_file_bytes(&vm, "/tmp/cuagent.pkg")
            .as_deref(),
        Some(expected.as_slice())
    );

    // Pull the same 200 KiB file back over a PullFile binary stream.
    let dst_file = tmp.path().join("pulled.pkg");
    let pulled = p
        .pull_file(&vm, "/tmp/cuagent.pkg", &dst_file)
        .await
        .unwrap();
    assert_eq!(pulled, expected.len() as u64);
    let actual = tokio::fs::read(&dst_file).await.unwrap();
    assert_eq!(actual, expected);

    // Verify staging directory has 0700 perms and no leftover temp files.
    let xfer_dir = harness.runner.checked_staging_dir(&vm).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = tokio::fs::metadata(&xfer_dir)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "staging dir must be 0700, got {mode:o}");
    }
    let mut rd = tokio::fs::read_dir(&xfer_dir).await.unwrap();
    assert!(rd.next_entry().await.unwrap().is_none());

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn large_stream_over_128_chunks_push_and_pull_is_lossless() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;
    let vm = p.create(&make_spec("tl-alice-bigpkg")).await.unwrap();
    p.start(&vm).await.unwrap();

    // 10 MiB = 160 chunks at 64 KiB each (exceeds the 128-slot channel bound).
    let len: usize = 10 * 1024 * 1024 + 137;
    let expected: Vec<u8> = (0..len)
        .map(|i| ((i.wrapping_mul(131) ^ (i >> 7)) & 0xff) as u8)
        .collect();
    let tmp = TempDir::new().unwrap();
    let src_file = tmp.path().join("EndpointAgent.pkg");
    tokio::fs::write(&src_file, &expected).await.unwrap();

    let pushed = p
        .push_file(&vm, &src_file, "/tmp/EndpointAgent.pkg")
        .await
        .unwrap();
    assert_eq!(pushed, expected.len() as u64);
    assert_eq!(
        harness
            .cli
            .guest_file_bytes(&vm, "/tmp/EndpointAgent.pkg")
            .as_deref(),
        Some(expected.as_slice())
    );

    let dst_file = tmp.path().join("pulled-big.pkg");
    let pulled = p
        .pull_file(&vm, "/tmp/EndpointAgent.pkg", &dst_file)
        .await
        .unwrap();
    assert_eq!(pulled, expected.len() as u64);
    let actual = tokio::fs::read(&dst_file).await.unwrap();
    assert_eq!(actual, expected);

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn file_stream_rejects_path_traversal_backend_ref() {
    let harness = spawn_connected_pair(1).await;
    let p = &harness.provider;
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("secret.json");
    tokio::fs::write(&src, b"{\"code\":\"top-secret\"}")
        .await
        .unwrap();

    for bad_ref in ["../escape", "/etc/passwd", "vm/../../pwn", ".hidden"] {
        let push_err = p.push_file(bad_ref, &src, "/tmp/x").await.unwrap_err();
        assert!(
            matches!(push_err, LabError::Invalid { .. }),
            "expected Invalid for push_file({bad_ref:?}), got {push_err:?}"
        );
        let dst = tmp.path().join("out");
        let pull_err = p.pull_file(bad_ref, "/tmp/x", &dst).await.unwrap_err();
        assert!(
            matches!(pull_err, LabError::Invalid { .. }),
            "expected Invalid for pull_file({bad_ref:?}), got {pull_err:?}"
        );
    }

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn real_runner_stdin_fallback_never_passes_secret_in_argv() {
    use std::os::unix::fs::PermissionsExt as _;

    use base64::Engine as _;
    use lab_tart::node::RealTartRunner;

    let tmp = TempDir::new().unwrap();
    let argv_log = tmp.path().join("argv.log");
    let stdin_log = tmp.path().join("stdin.log");
    let fake_tart = tmp.path().join("fake-tart.sh");

    let script = format!(
        r#"#!/bin/sh
# First call (VirtioFS cp check) has no "-i" flag -> return 44 to trigger stdin fallback.
if [ "$1" = "exec" ] && [ "$2" != "-i" ]; then
    exit 44
fi
printf '%s\n' "$@" > "{argv}"
cat > "{stdin}"
exit 0
"#,
        argv = argv_log.display(),
        stdin = stdin_log.display(),
    );
    tokio::fs::write(&fake_tart, script).await.unwrap();
    tokio::fs::set_permissions(&fake_tart, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();

    let mut cfg = common::test_node_config(1);
    cfg.tart_bin = fake_tart.display().to_string();
    cfg.data_dir = tmp.path().join("data");
    let runner = RealTartRunner::new(&cfg);

    // checked_staging_dir itself must reject traversal.
    assert!(runner.checked_staging_dir("../escape").is_err());

    let stage_dir = runner.checked_staging_dir("tl-alice-mac-1").unwrap();
    tokio::fs::create_dir_all(&stage_dir).await.unwrap();
    let staged = stage_dir.join("push-secret.tmp");
    let secret_payload = br#"{"RegistrationCode":"SUPER-SECRET-CODE-9999"}"#;
    tokio::fs::write(&staged, secret_payload).await.unwrap();

    let written = runner
        .push_staged_file("tl-alice-mac-1", &staged, "/tmp/EndpointAgent.json")
        .await
        .unwrap();
    assert_eq!(written, secret_payload.len() as u64);

    let captured_argv = tokio::fs::read_to_string(&argv_log).await.unwrap();
    assert!(
        captured_argv.lines().any(|l| l == "-i"),
        "expected `tart exec -i`, got:\n{captured_argv}"
    );
    assert!(
        !captured_argv.contains("SUPER-SECRET-CODE-9999"),
        "secret leaked into argv:\n{captured_argv}"
    );
    // Also verify the base64-encoded secret is not in argv.
    let b64_secret = base64::engine::general_purpose::STANDARD.encode(secret_payload);
    assert!(
        !captured_argv.contains(&b64_secret),
        "base64 secret leaked into argv:\n{captured_argv}"
    );

    // And verify the exact base64 payload arrived via stdin.
    let captured_stdin = tokio::fs::read_to_string(&stdin_log).await.unwrap();
    assert_eq!(captured_stdin, b64_secret);
}
