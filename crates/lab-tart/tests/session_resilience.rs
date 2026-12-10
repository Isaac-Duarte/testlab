mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use lab_core::{LabError, NodeCapacity, NodeStatus, Provider};
use lab_tart::node::{HostMetrics, TartRunner, run_session};
use lab_tart::{NodeHub, NodeHubConfig, NodeMessage, PROTOCOL_VERSION, TartProvider, WsFrame};
use tokio_util::sync::CancellationToken;

use common::{MockMetrics, MockTartRunner, spawn_connected_pair, test_node_config, ws_pair};

#[tokio::test]
async fn offline_node_returns_backend_error_on_list_and_reports_offline_status() {
    let hub = Arc::new(NodeHub::new(NodeHubConfig::new(
        "mac-node",
        "MacBook Pro",
        "labd-inst",
        1,
    )));
    let provider = TartProvider::new(hub.clone(), 30);

    assert!(!hub.is_online());
    assert_eq!(hub.node_info().status, NodeStatus::Offline);
    let err = provider.list().await.unwrap_err();
    assert!(
        matches!(err, LabError::Backend { .. }),
        "expected Backend error, got {err:?}"
    );

    // Connect, verify online, then shut down the client and verify clean offline transition.
    let harness = spawn_connected_pair(1).await;
    assert!(harness.hub.is_online());
    harness.client_shutdown.cancel();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while harness.hub.is_online() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "hub did not transition to Offline after client disconnect"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(harness.hub.node_info().status, NodeStatus::Offline);
    assert!(matches!(
        harness.provider.list().await,
        Err(LabError::Backend { .. })
    ));

    harness.server_shutdown.cancel();
}

#[tokio::test]
async fn session_replacement_fails_old_inflight_rpc_and_stays_online() {
    let hub_cfg = NodeHubConfig::new("mac-node", "MacBook Pro", "labd-inst", 1);
    let hub = Arc::new(NodeHub::new(hub_cfg));
    let provider = TartProvider::new(hub.clone(), 30);

    // Session 1 with a runner whose `exec` pauses so we have an in-flight RPC during reconnect.
    let runner1 = Arc::new(MockTartRunner::new());
    runner1.pause_exec.store(true, Ordering::SeqCst);
    let metrics1: Arc<dyn HostMetrics> = Arc::new(MockMetrics);
    let cfg1 = test_node_config(1);
    let (s1_ws, c1_ws) = ws_pair();
    let s1_cancel = CancellationToken::new();
    let c1_cancel = CancellationToken::new();

    let h1 = hub.clone();
    let s1_handle = tokio::spawn(async move { h1.accept_session(s1_ws, s1_cancel).await });
    let r1: Arc<dyn TartRunner> = runner1.clone();
    let c1_cancel_clone = c1_cancel.clone();
    tokio::spawn(async move {
        let _ = run_session(c1_ws, &cfg1, r1, metrics1, c1_cancel_clone).await;
    });

    while !hub.is_online() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Start a blocking RPC on session 1.
    let p_inflight = TartProvider::new(hub.clone(), 30);
    let inflight = tokio::spawn(async move {
        p_inflight
            .exec(
                "personal-dev-vm",
                "/bin/sleep",
                &["10".into()],
                Some(Duration::from_secs(10)),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Connect session 2 (same node_id) to replace session 1 atomically.
    let runner2 = Arc::new(MockTartRunner::new());
    let metrics2: Arc<dyn HostMetrics> = Arc::new(MockMetrics);
    let cfg2 = test_node_config(1);
    let (s2_ws, c2_ws) = ws_pair();
    let s2_cancel = CancellationToken::new();
    let c2_cancel = CancellationToken::new();

    let h2 = hub.clone();
    let s2_cancel_clone = s2_cancel.clone();
    tokio::spawn(async move {
        let _ = h2.accept_session(s2_ws, s2_cancel_clone).await;
    });
    let r2: Arc<dyn TartRunner> = runner2;
    let c2_cancel_clone = c2_cancel.clone();
    tokio::spawn(async move {
        let _ = run_session(c2_ws, &cfg2, r2, metrics2, c2_cancel_clone).await;
    });

    // Session 1's in-flight RPC must fail promptly with Backend error, and session 1 must exit.
    let inflight_res = tokio::time::timeout(Duration::from_secs(3), inflight)
        .await
        .expect("in-flight RPC did not fail on session replacement")
        .unwrap();
    assert!(matches!(inflight_res, Err(LabError::Backend { .. })));

    let _ = tokio::time::timeout(Duration::from_secs(3), s1_handle)
        .await
        .expect("old session task did not exit");

    // Hub must remain Online on session 2 (old session teardown must NOT clobber it).
    assert!(hub.is_online());
    let list = provider.list().await.unwrap();
    assert!(list.iter().any(|m| m.backend_ref == "personal-dev-vm"));

    c1_cancel.cancel();
    runner1.block_exec.notify_waiters();
    c2_cancel.cancel();
    s2_cancel.cancel();
}

#[tokio::test]
async fn liveness_timeout_marks_silent_node_offline() {
    let mut cfg = NodeHubConfig::new("mac-node", "MacBook Pro", "labd-inst", 1);
    cfg.liveness_timeout = Duration::from_millis(200);
    let hub = Arc::new(NodeHub::new(cfg));

    let (server_ws, mut client_ws) = ws_pair();
    let shutdown = CancellationToken::new();

    let h = hub.clone();
    let s_cancel = shutdown.clone();
    let server_task = tokio::spawn(async move { h.accept_session(server_ws, s_cancel).await });

    // Send a valid Hello and read Welcome, then go completely silent.
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "mac-node".into(),
        node_name: "Silent Mac".into(),
        version: "0.1.0".into(),
        capacity: NodeCapacity {
            hostname: "silent.local".into(),
            memory_total_mib: 32_768,
            memory_available_mib: 20_000,
            memory_reserved_mib: 8_192,
            disk_total_gib: 500,
            disk_free_gib: 250,
            cpu_threads: 10,
            max_vms: 1,
            running_vms: 0,
            cached_images: Vec::new(),
        },
    };
    client_ws
        .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let welcome = client_ws.next().await.unwrap().unwrap();
    assert!(matches!(welcome, WsFrame::Text(_)));
    assert!(hub.is_online());

    // Wait for liveness timeout to fire and tear down the session.
    let res = tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("server session did not time out on silent peer")
        .unwrap();
    assert!(res.is_ok());
    assert!(!hub.is_online());
    assert_eq!(hub.node_info().status, NodeStatus::Offline);
}
