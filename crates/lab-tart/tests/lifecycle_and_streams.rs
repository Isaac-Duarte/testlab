mod common;

use std::time::Duration;

use lab_core::{
    ConsoleProtocol, ConsoleScope, CreateSpec, LabError, MachineState, NodeStatus, OsFamily,
    Ownership, Provider, ProviderKind, Resources,
};
use lab_tart::node::TartRunner as _;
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

    // Unsupported provider methods return clean LabError::Unsupported.
    assert!(matches!(
        p.send_key(&vm1, &[28]).await,
        Err(LabError::Unsupported { .. })
    ));
    assert!(matches!(
        p.screenshot(&vm1).await,
        Err(LabError::Unsupported { .. })
    ));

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

    // consoles() binds an ephemeral loopback bridge on 127.0.0.1:<port>.
    let endpoints = p.consoles(&vm).await.unwrap();
    assert_eq!(endpoints.len(), 1);
    let ep = &endpoints[0];
    assert_eq!(ep.protocol, ConsoleProtocol::Vnc);
    assert_eq!(ep.scope, ConsoleScope::HostLoopback);
    assert_eq!(ep.host, "127.0.0.1");
    assert_eq!(ep.password.as_deref(), Some("mock-vnc-passphrase"));
    assert_ne!(ep.port, 0);

    // Connect as `guacd` would and verify RFB banner + bidirectional echo across the WS tunnel.
    let mut guacd = TcpStream::connect(("127.0.0.1", ep.port)).await.unwrap();
    let mut banner = [0u8; 12];
    guacd.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"RFB 003.008\n");

    let payload = b"client-rfb-handshake-and-key-events";
    guacd.write_all(payload).await.unwrap();
    let mut echoed = vec![0u8; payload.len()];
    guacd.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, payload);

    // Single-accept listener must have been dropped right after `guacd` attached.
    let second = TcpStream::connect(("127.0.0.1", ep.port)).await;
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
            .runner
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

    // Verify no leftover temp staging files in the node's staging directory.
    let mut rd = tokio::fs::read_dir(harness.runner.staging_dir(&vm))
        .await
        .unwrap();
    assert!(rd.next_entry().await.unwrap().is_none());

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}
