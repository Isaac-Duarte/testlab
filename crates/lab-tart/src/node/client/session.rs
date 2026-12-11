//! Per-connection WebSocket session driver (`run_session`) handling `Hello`/`Welcome`,
//! periodic heartbeats + WebSocket pings, and lossless inbound frame dispatch.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::rpc::dispatch_rpc;
use super::streams::{NodeOutbound, NodeStreamInbound, handle_stream, send_json};
use crate::hub::lock_unpoison;
use crate::node::config::NodeConfig;
use crate::node::metrics::HostMetrics;
use crate::node::runner::TartRunner;
use crate::protocol::{
    HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT, MAX_MACOS_CONCURRENT_VMS, NodeMessage, PROTOCOL_VERSION,
    RpcError, WsFrame, decode_stream_frame,
};

const CONTROL_CAP: usize = 256;
const DATA_CAP: usize = 256;
const STREAM_IN_CAP: usize = 128;
const STREAM_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

type NodeStreamMap = Arc<Mutex<HashMap<u32, mpsc::Sender<NodeStreamInbound>>>>;

/// Drive a single node WebSocket session over any transport-agnostic [`WsFrame`] `Stream + Sink`
/// using the default [`HEARTBEAT_INTERVAL`] and [`LIVENESS_TIMEOUT`].
///
/// Exposed publicly so integration tests can wire `run_session` directly to [`crate::NodeHub`]
/// over an in-memory duplex channel.
pub async fn run_session<S, E>(
    ws: S,
    config: &NodeConfig,
    runner: Arc<dyn TartRunner>,
    metrics: Arc<dyn HostMetrics>,
    shutdown: CancellationToken,
) -> Result<(), String>
where
    S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
    E: Display + Send,
{
    run_session_with_timeouts(
        ws,
        config,
        runner,
        metrics,
        HEARTBEAT_INTERVAL,
        LIVENESS_TIMEOUT,
        shutdown,
    )
    .await
}

/// Like [`run_session`], with explicit `heartbeat_interval` and `liveness_timeout` bounds
/// (used by deterministic integration tests).
pub async fn run_session_with_timeouts<S, E>(
    ws: S,
    config: &NodeConfig,
    runner: Arc<dyn TartRunner>,
    metrics: Arc<dyn HostMetrics>,
    heartbeat_interval: Duration,
    liveness_timeout: Duration,
    shutdown: CancellationToken,
) -> Result<(), String>
where
    S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
    E: Display + Send,
{
    let (mut ws_sink, mut ws_stream) = ws.split();

    // 1. Sample initial capacity and send Hello.
    let initial_cap = sample_capacity(config.max_vms, runner.as_ref(), metrics.as_ref()).await;
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: config.node_id.clone(),
        node_name: config.node_name.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        capacity: initial_cap,
    };
    let hello_json = serde_json::to_string(&hello).map_err(|e| format!("encode Hello: {e}"))?;
    ws_sink
        .send(WsFrame::Text(hello_json))
        .await
        .map_err(|e| format!("send Hello: {e}"))?;

    // 2. Wait for Welcome.
    let welcome = match tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(WsFrame::Text(t)) => return Ok(t),
                Ok(WsFrame::Ping(p)) => {
                    let _ = ws_sink.send(WsFrame::Pong(p)).await;
                }
                Ok(WsFrame::Pong(_)) => {}
                Ok(WsFrame::Close(r)) => {
                    return Err(format!(
                        "server closed before Welcome: {}",
                        r.unwrap_or_else(|| "normal".into())
                    ));
                }
                Ok(WsFrame::Binary(_)) => {
                    return Err("unexpected binary frame before Welcome".into());
                }
                Err(e) => return Err(format!("read error before Welcome: {e}")),
            }
        }
        Err("stream ended before Welcome".into())
    })
    .await
    {
        Ok(Ok(text)) => serde_json::from_str::<NodeMessage>(&text)
            .map_err(|e| format!("invalid Welcome JSON: {e}"))?,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("timed out waiting for Welcome".into()),
    };

    let NodeMessage::Welcome {
        protocol_version,
        labd_instance_id,
        max_vms: server_max_vms,
    } = welcome
    else {
        return Err("first server message was not Welcome".into());
    };
    if protocol_version != PROTOCOL_VERSION {
        return Err(format!(
            "protocol version mismatch: server={protocol_version}, node={PROTOCOL_VERSION}"
        ));
    }

    let effective_max_vms = config
        .max_vms
        .min(server_max_vms)
        .clamp(1, MAX_MACOS_CONCURRENT_VMS);
    let labd_instance_id = Arc::new(labd_instance_id);
    tracing::info!(
        labd_instance_id = %labd_instance_id,
        effective_max_vms,
        "handshake complete"
    );

    let session_cancel = CancellationToken::new();
    let (control_tx, mut control_rx) = mpsc::channel::<WsFrame>(CONTROL_CAP);
    let (data_tx, mut data_rx) = mpsc::channel::<WsFrame>(DATA_CAP);
    let outbound = NodeOutbound {
        control: control_tx.clone(),
        data: data_tx,
    };
    let streams: NodeStreamMap = Arc::new(Mutex::new(HashMap::new()));

    // 3a. Spawn lightweight WS Ping loop on the high-priority control channel so slow metrics
    // sampling or bulk binary streams can never starve server/node liveness checks.
    {
        let ping_tx = control_tx.clone();
        let ping_cancel = session_cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(heartbeat_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    () = ping_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if ping_tx.send(WsFrame::Ping(Vec::new())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3b. Spawn periodic capacity Heartbeat loop independently from WS Pings, bounding
    // `sample_capacity()` so a stalled metrics/runner probe cannot hang the heartbeat task.
    {
        let hb_tx = control_tx.clone();
        let hb_runner = runner.clone();
        let hb_metrics = metrics.clone();
        let hb_cancel = session_cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(heartbeat_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    () = hb_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let sample = tokio::select! {
                            () = hb_cancel.cancelled() => break,
                            res = tokio::time::timeout(
                                heartbeat_interval,
                                sample_capacity(
                                    effective_max_vms,
                                    hb_runner.as_ref(),
                                    hb_metrics.as_ref(),
                                ),
                            ) => res,
                        };
                        match sample {
                            Ok(cap) => {
                                if send_json(&hb_tx, &NodeMessage::Heartbeat { capacity: cap })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(_) => {
                                tracing::warn!(
                                    timeout_secs = heartbeat_interval.as_secs(),
                                    "capacity sampling timed out; skipping Heartbeat payload (WS Ping stays active)"
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    // 4. Drive outbound writer and inbound reader concurrently, prioritizing control frames
    // over bulk binary data chunks and enforcing a node-side liveness watchdog against
    // half-open NAT/firewall drops.
    let writer_fut = async {
        loop {
            let frame = tokio::select! {
                biased;
                ctrl = control_rx.recv() => match ctrl {
                    Some(f) => f,
                    None => return Err("outbound control channel closed".into()),
                },
                data = data_rx.recv() => match data {
                    Some(f) => f,
                    None => return Err("outbound data channel closed".into()),
                },
            };
            if let Err(e) = ws_sink.send(frame).await {
                return Err(format!("outbound send error: {e}"));
            }
        }
    };

    let reader_fut = async {
        let mut last_activity = Instant::now();
        let tick = (liveness_timeout / 3).max(Duration::from_millis(50));
        let mut liveness_timer = tokio::time::interval(tick);
        liveness_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    break Ok(());
                }
                _ = liveness_timer.tick() => {
                    if last_activity.elapsed() >= liveness_timeout {
                        break Err(format!(
                            "liveness timeout ({}s without server frames)",
                            liveness_timeout.as_secs()
                        ));
                    }
                }
                incoming = ws_stream.next() => {
                    match incoming {
                        Some(Ok(frame)) => {
                            last_activity = Instant::now();
                            match frame {
                                WsFrame::Text(text) => {
                                    handle_server_text(
                                        &text,
                                        &outbound,
                                        &runner,
                                        &labd_instance_id,
                                        effective_max_vms,
                                        &streams,
                                        &session_cancel,
                                        &shutdown,
                                    )
                                    .await;
                                }
                                WsFrame::Binary(bytes) => {
                                    if let Some((stream_id, payload)) = decode_stream_frame(&bytes) {
                                        deliver_node_stream(
                                            stream_id,
                                            NodeStreamInbound::Data(payload.to_vec()),
                                            &streams,
                                            &control_tx,
                                            &shutdown,
                                        )
                                        .await;
                                    }
                                }
                                WsFrame::Ping(p) => {
                                    match control_tx.try_send(WsFrame::Pong(p)) {
                                        Ok(()) => {}
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            tracing::warn!(
                                                "outbound control queue full; dropping Pong reply to avoid reader stall"
                                            );
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => {
                                            break Err("pong send error: outbound closed".into());
                                        }
                                    }
                                }
                                WsFrame::Pong(_) => {}
                                WsFrame::Close(reason) => {
                                    break Err(format!(
                                        "server closed WebSocket ({})",
                                        reason.unwrap_or_else(|| "normal".into())
                                    ));
                                }
                            }
                        }
                        Some(Err(e)) => {
                            break Err(format!("inbound read error: {e}"));
                        }
                        None => {
                            break Err("WebSocket stream ended".into());
                        }
                    }
                }
            }
        }
    };

    let result = tokio::select! {
        res = writer_fut => res,
        res = reader_fut => res,
    };

    if result.is_ok() {
        let _ = ws_sink
            .send(WsFrame::Close(Some("node shutting down".into())))
            .await;
    }

    session_cancel.cancel();
    for (_, tx) in lock_unpoison(&streams).drain() {
        let _ = tx.try_send(NodeStreamInbound::Close);
    }
    result
}

async fn sample_capacity(
    max_vms: u32,
    runner: &dyn TartRunner,
    metrics: &dyn HostMetrics,
) -> lab_core::NodeCapacity {
    let running = runner.running_vm_count().await;
    let cached = runner.cached_oci_images().await;
    metrics.sample(max_vms, running, cached).await
}

async fn deliver_node_stream(
    stream_id: u32,
    item: NodeStreamInbound,
    streams: &NodeStreamMap,
    control_tx: &mpsc::Sender<WsFrame>,
    shutdown: &CancellationToken,
) {
    let tx = lock_unpoison(streams).get(&stream_id).cloned();
    let Some(tx) = tx else {
        return;
    };
    let delivered = tokio::select! {
        () = shutdown.cancelled() => return,
        res = tokio::time::timeout(STREAM_DELIVERY_TIMEOUT, tx.send(item)) => res,
    };
    match delivered {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            lock_unpoison(streams).remove(&stream_id);
        }
        Err(_) => {
            tracing::warn!(
                stream_id,
                "closing node stream whose handler stalled past backpressure timeout"
            );
            if let Some(dropped_tx) = lock_unpoison(streams).remove(&stream_id) {
                let _ = dropped_tx.try_send(NodeStreamInbound::Close);
            }
            if let Ok(text) = serde_json::to_string(&NodeMessage::StreamClose {
                stream_id,
                bytes_transferred: None,
                error: Some(RpcError::timeout(
                    "Node stream handler stalled while draining frames",
                    None,
                )),
            }) {
                let _ = control_tx.try_send(WsFrame::Text(text));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_text(
    text: &str,
    outbound: &NodeOutbound,
    runner: &Arc<dyn TartRunner>,
    labd_instance_id: &Arc<String>,
    effective_max_vms: u32,
    streams: &NodeStreamMap,
    session_cancel: &CancellationToken,
    shutdown: &CancellationToken,
) {
    let msg = match serde_json::from_str::<NodeMessage>(text) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "ignoring malformed server message");
            return;
        }
    };

    match msg {
        NodeMessage::RpcRequest { id, op, .. } => {
            let tx = outbound.control.clone();
            let runner = runner.clone();
            let instance_id = labd_instance_id.clone();
            tokio::spawn(async move {
                let result =
                    dispatch_rpc(runner.as_ref(), &instance_id, effective_max_vms, op).await;
                let _ = send_json(&tx, &NodeMessage::RpcResponse { id, result }).await;
            });
        }
        NodeMessage::StreamOpen { stream_id, target } => {
            let (in_tx, in_rx) = mpsc::channel(STREAM_IN_CAP);
            lock_unpoison(streams).insert(stream_id, in_tx);
            let out = outbound.clone();
            let runner = runner.clone();
            let streams_map = streams.clone();
            let cancel = session_cancel.clone();
            tokio::spawn(async move {
                handle_stream(stream_id, target, in_rx, out, runner, cancel).await;
                lock_unpoison(&streams_map).remove(&stream_id);
            });
        }
        NodeMessage::StreamFin { stream_id } => {
            deliver_node_stream(
                stream_id,
                NodeStreamInbound::Fin,
                streams,
                &outbound.control,
                shutdown,
            )
            .await;
        }
        NodeMessage::StreamClose { stream_id, .. } => {
            // Remove and drop the channel sender without awaiting so a stalled stream handler
            // can never block the session reader loop; the handler observes Close or channel EOF.
            if let Some(tx) = lock_unpoison(streams).remove(&stream_id) {
                let _ = tx.try_send(NodeStreamInbound::Close);
            }
        }
        other => {
            tracing::debug!(?other, "ignoring unexpected server control message");
        }
    }
}
