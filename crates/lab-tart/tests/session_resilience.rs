mod common;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::{LabError, NodeCapacity, NodeStatus, Provider};
use lab_tart::node::{HostMetrics, TartRunner, run_session, run_session_with_timeouts};
use lab_tart::{
    NodeHub, NodeHubConfig, NodeMessage, PROTOCOL_VERSION, StreamTarget, TartProvider, WsFrame,
};
use tokio::sync::{Notify, mpsc};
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

#[tokio::test]
async fn node_liveness_timeout_closes_silent_server_session() {
    let (mut server_ws, client_ws) = ws_pair();
    let cfg = test_node_config(1);
    let runner: Arc<dyn TartRunner> = Arc::new(MockTartRunner::new());
    let metrics: Arc<dyn HostMetrics> = Arc::new(MockMetrics);
    let shutdown = CancellationToken::new();

    let c_shutdown = shutdown.clone();
    let client_task = tokio::spawn(async move {
        run_session_with_timeouts(
            client_ws,
            &cfg,
            runner,
            metrics,
            Duration::from_millis(60),
            Duration::from_millis(200),
            c_shutdown,
        )
        .await
    });

    // Receive Hello and reply with Welcome, then drop into total silence (no Pongs or frames).
    let hello = server_ws.next().await.unwrap().unwrap();
    assert!(matches!(hello, WsFrame::Text(_)));
    let welcome = NodeMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
        labd_instance_id: "labd-inst".into(),
        max_vms: 1,
    };
    server_ws
        .send(WsFrame::Text(serde_json::to_string(&welcome).unwrap()))
        .await
        .unwrap();

    // Node must tear down the half-open session on its own liveness timeout.
    let res = tokio::time::timeout(Duration::from_secs(3), client_task)
        .await
        .expect("node session hung forever on silent server")
        .unwrap();
    let err = res.expect_err("expected liveness timeout error");
    assert!(
        err.contains("liveness timeout"),
        "expected liveness timeout error, got: {err}"
    );
}

struct FirstFastThenBlock {
    gate: Arc<std::sync::atomic::AtomicBool>,
    notify: Arc<Notify>,
}

#[async_trait]
impl HostMetrics for FirstFastThenBlock {
    async fn sample(
        &self,
        max_vms: u32,
        running_vms: u32,
        cached_images: Vec<String>,
    ) -> NodeCapacity {
        if self.gate.swap(true, Ordering::SeqCst) {
            self.notify.notified().await;
        }
        MockMetrics
            .sample(max_vms, running_vms, cached_images)
            .await
    }
}

#[tokio::test]
async fn slow_metrics_probe_does_not_starve_node_ws_pings() {
    let (mut server_ws, client_ws) = ws_pair();
    let cfg = test_node_config(1);
    let runner: Arc<dyn TartRunner> = Arc::new(MockTartRunner::new());
    let release_metrics = Arc::new(Notify::new());
    // Allow initial Hello sample to succeed immediately, then stall subsequent samples.
    let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let metrics: Arc<dyn HostMetrics> = Arc::new(FirstFastThenBlock {
        gate,
        notify: release_metrics.clone(),
    });
    let shutdown = CancellationToken::new();

    let c_shutdown = shutdown.clone();
    let client_task = tokio::spawn(async move {
        run_session_with_timeouts(
            client_ws,
            &cfg,
            runner,
            metrics,
            Duration::from_millis(60),
            Duration::from_secs(5),
            c_shutdown,
        )
        .await
    });

    let hello = server_ws.next().await.unwrap().unwrap();
    assert!(matches!(hello, WsFrame::Text(_)));
    let welcome = NodeMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
        labd_instance_id: "labd-inst".into(),
        max_vms: 1,
    };
    server_ws
        .send(WsFrame::Text(serde_json::to_string(&welcome).unwrap()))
        .await
        .unwrap();

    // Even though sample_capacity() is blocked, Ping frames must still arrive promptly.
    let frame = tokio::time::timeout(Duration::from_secs(2), server_ws.next())
        .await
        .expect("timed out waiting for Ping while metrics probe is blocked")
        .unwrap()
        .unwrap();
    assert!(
        matches!(frame, WsFrame::Ping(_)),
        "expected WsFrame::Ping, got {frame:?}"
    );

    shutdown.cancel();
    release_metrics.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
}

/// Bounded-capacity `WsFrame` transport that backpressures `poll_ready` when full so tests can
/// observe strict control-over-data prioritization in `writer_fut`.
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

#[tokio::test]
async fn control_frames_preempt_queued_binary_data_chunks() {
    // 1-slot channel from server -> client so we can build up queued binary chunks in hub's data_tx.
    let (s2c_tx, mut s2c_rx) = mpsc::channel::<WsFrame>(1);
    let (c2s_tx, c2s_rx) = mpsc::channel::<WsFrame>(64);
    let server_ws = BackpressureWs {
        tx: tokio_util::sync::PollSender::new(s2c_tx),
        rx: c2s_rx,
    };

    let hub = Arc::new(NodeHub::new(NodeHubConfig::new(
        "mac-node",
        "MacBook Pro",
        "labd-inst",
        1,
    )));
    let shutdown = CancellationToken::new();
    let h = hub.clone();
    let s_cancel = shutdown.clone();
    tokio::spawn(async move {
        let _ = h.accept_session(server_ws, s_cancel).await;
    });

    // Complete Hello/Welcome handshake.
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "mac-node".into(),
        node_name: "Mac".into(),
        version: "0.1.0".into(),
        capacity: MockMetrics.sample(1, 0, vec![]).await,
    };
    c2s_tx
        .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let welcome = s2c_rx.recv().await.unwrap();
    assert!(matches!(welcome, WsFrame::Text(_)));
    while !hub.is_online() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Open a stream so we can queue multiple binary chunks into hub's data_tx.
    let hub_open = hub.clone();
    let open_task = tokio::spawn(async move {
        hub_open
            .open_stream(
                StreamTarget::PushFile {
                    backend_ref: "tl-vm".into(),
                    guest_path: "/tmp/big".into(),
                    size_bytes: 10 * 1024,
                },
                Duration::from_secs(5),
            )
            .await
    });
    let open_frame = s2c_rx.recv().await.unwrap();
    let WsFrame::Text(open_json) = open_frame else {
        panic!("expected StreamOpen text frame");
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
    let stream = open_task.await.unwrap().unwrap();

    // Pause draining `s2c_rx` while queueing 20 binary chunks into hub's data_tx.
    for i in 0u8..20 {
        stream.send_chunk(&[i; 1024]).await.unwrap();
    }
    // Give writer_fut a moment to park with the 1-slot s2c channel full and remaining chunks in data_rx.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Now send a Ping from the node; hub's Pong goes onto high-priority control_tx.
    c2s_tx.send(WsFrame::Ping(b"hi".to_vec())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Drain `s2c_rx`: at most 2 binary frames can already be in flight (1 in s2c_rx + 1 in writer_fut);
    // the Pong MUST arrive well before the remaining 18 queued binary chunks!
    let mut binary_before_pong = 0usize;
    let mut saw_pong = false;
    for _ in 0..25 {
        match tokio::time::timeout(Duration::from_secs(2), s2c_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            WsFrame::Pong(p) => {
                assert_eq!(p, b"hi");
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
async fn pull_file_enforces_max_bytes_limit() {
    let harness = spawn_connected_pair(1).await;
    // Seed a 2 KiB guest file via push_file, then attempt a PullFile with max_bytes = 256.
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("big.bin");
    std::fs::write(&src, vec![0xABu8; 2048]).unwrap();
    harness
        .provider
        .push_file("personal-dev-vm", &src, "/tmp/big.bin")
        .await
        .unwrap();

    let err = harness
        .hub
        .open_stream(
            StreamTarget::PullFile {
                backend_ref: "personal-dev-vm".into(),
                guest_path: "/tmp/big.bin".into(),
                max_bytes: 256,
            },
            Duration::from_secs(5),
        )
        .await
        .err()
        .expect("expected PullFile exceeding max_bytes to fail");
    assert!(
        matches!(err, LabError::Invalid { .. }),
        "expected LabError::Invalid, got {err:?}"
    );
    assert!(
        err.to_string().contains("256"),
        "expected error mentioning byte cap, got: {err}"
    );

    harness.client_shutdown.cancel();
    harness.server_shutdown.cancel();
}
