//! Per-connection WebSocket session driver (`run_session`) handling `Hello`/`Welcome`,
//! periodic heartbeats + WebSocket pings, and lossless inbound frame dispatch.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::rpc::dispatch_rpc;
use super::streams::{NodeStreamInbound, handle_stream, send_json};
use crate::hub::lock_unpoison;
use crate::node::config::NodeConfig;
use crate::node::metrics::HostMetrics;
use crate::node::runner::TartRunner;
use crate::protocol::{
    HEARTBEAT_INTERVAL, MAX_MACOS_CONCURRENT_VMS, NodeMessage, PROTOCOL_VERSION, RpcError, WsFrame,
    decode_stream_frame,
};

const OUTBOUND_CAP: usize = 256;
const STREAM_IN_CAP: usize = 128;
const STREAM_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

type NodeStreamMap = Arc<Mutex<HashMap<u32, mpsc::Sender<NodeStreamInbound>>>>;

/// Drive a single node WebSocket session over any transport-agnostic [`WsFrame`] `Stream + Sink`.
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
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<WsFrame>(OUTBOUND_CAP);
    let streams: NodeStreamMap = Arc::new(Mutex::new(HashMap::new()));

    // 3. Spawn 25s heartbeat + WS Ping loop to stay well below Cloudflare's 100s idle timeout.
    {
        let hb_tx = outbound_tx.clone();
        let hb_runner = runner.clone();
        let hb_metrics = metrics.clone();
        let hb_cancel = session_cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(HEARTBEAT_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    () = hb_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let cap = sample_capacity(
                            effective_max_vms,
                            hb_runner.as_ref(),
                            hb_metrics.as_ref(),
                        )
                        .await;
                        if send_json(&hb_tx, &NodeMessage::Heartbeat { capacity: cap }).await.is_err() {
                            break;
                        }
                        if hb_tx.send(WsFrame::Ping(Vec::new())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 4. Drive outbound writer and inbound reader concurrently so lossless backpressure on
    // large push_file / VNC streams never blocks outbound RPC responses, pings, or StreamClose.
    let writer_fut = async {
        while let Some(frame) = outbound_rx.recv().await {
            if let Err(e) = ws_sink.send(frame).await {
                return Err(format!("outbound send error: {e}"));
            }
        }
        Err("outbound channel closed".into())
    };

    let reader_fut = async {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    break Ok(());
                }
                incoming = ws_stream.next() => {
                    match incoming {
                        Some(Ok(WsFrame::Text(text))) => {
                            handle_server_text(
                                &text,
                                &outbound_tx,
                                &runner,
                                &labd_instance_id,
                                effective_max_vms,
                                &streams,
                                &session_cancel,
                                &shutdown,
                            )
                            .await;
                        }
                        Some(Ok(WsFrame::Binary(bytes))) => {
                            if let Some((stream_id, payload)) = decode_stream_frame(&bytes) {
                                deliver_node_stream(
                                    stream_id,
                                    NodeStreamInbound::Data(payload.to_vec()),
                                    &streams,
                                    &outbound_tx,
                                    &shutdown,
                                )
                                .await;
                            }
                        }
                        Some(Ok(WsFrame::Ping(p))) => {
                            if outbound_tx.send(WsFrame::Pong(p)).await.is_err() {
                                break Err("pong send error: outbound closed".into());
                            }
                        }
                        Some(Ok(WsFrame::Pong(_))) => {}
                        Some(Ok(WsFrame::Close(reason))) => {
                            break Err(format!(
                                "server closed WebSocket ({})",
                                reason.unwrap_or_else(|| "normal".into())
                            ));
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
    outbound_tx: &mpsc::Sender<WsFrame>,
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
            let _ = send_json(
                outbound_tx,
                &NodeMessage::StreamClose {
                    stream_id,
                    bytes_transferred: None,
                    error: Some(RpcError::timeout(
                        "Node stream handler stalled while draining frames",
                        None,
                    )),
                },
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_text(
    text: &str,
    outbound_tx: &mpsc::Sender<WsFrame>,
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
            let tx = outbound_tx.clone();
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
            let tx = outbound_tx.clone();
            let runner = runner.clone();
            let streams_map = streams.clone();
            let cancel = session_cancel.clone();
            tokio::spawn(async move {
                handle_stream(stream_id, target, in_rx, tx, runner, cancel).await;
                lock_unpoison(&streams_map).remove(&stream_id);
            });
        }
        NodeMessage::StreamFin { stream_id } => {
            deliver_node_stream(
                stream_id,
                NodeStreamInbound::Fin,
                streams,
                outbound_tx,
                shutdown,
            )
            .await;
        }
        NodeMessage::StreamClose { stream_id, .. } => {
            let removed = lock_unpoison(streams).remove(&stream_id);
            if let Some(tx) = removed {
                let _ = tokio::select! {
                    () = shutdown.cancelled() => Ok(Ok(())),
                    res = tokio::time::timeout(STREAM_DELIVERY_TIMEOUT, tx.send(NodeStreamInbound::Close)) => res,
                };
            }
        }
        other => {
            tracing::debug!(?other, "ignoring unexpected server control message");
        }
    }
}
