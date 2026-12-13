//! Worker-side Protocol v2 WebSocket session loop: `Hello`/`Welcome`, decoupled `Ping` and
//! `sample_capacity()` `Heartbeat` tasks, priority control lane (`biased;`), non-blocking WS
//! reader, per-stream credit flow control, 75s liveness watchdog, and cooperative `RpcCancel`.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::Provider;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::rpc::dispatch_rpc;
use super::streams::{NodeOutbound, NodeStreamInbound, NodeStreamSlot, handle_stream};
use super::{ConsoleDialer, NodeClientConfig, NodeHooks, NodeMetricsProbe, WelcomeInfo};
use lab_node_proto::protocol::{
    HANDSHAKE_TIMEOUT, MAX_STREAM_CHUNK_BYTES, MIN_UPDATE_PROTOCOL_VERSION, NodeMessage,
    NodeRpcResult, PROTOCOL_VERSION, RpcError, WsFrame, decode_stream_frame,
};
use lab_node_proto::util::{add_bounded_credits, lock_unpoison, send_json, try_send_json};

const CONTROL_CAP: usize = 256;
const DATA_CAP: usize = 256;
const CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

type NodeStreamMap = Arc<Mutex<HashMap<u32, NodeStreamSlot>>>;
type ActiveRpcMap = Arc<Mutex<HashMap<u64, CancellationToken>>>;

pub(super) async fn run_session<S, E>(
    ws: S,
    config: &NodeClientConfig,
    provider: &Arc<dyn Provider>,
    metrics: &Arc<dyn NodeMetricsProbe>,
    console_dialer: &Arc<dyn ConsoleDialer>,
    hooks: &Arc<dyn NodeHooks>,
    shutdown: CancellationToken,
) -> Result<(), String>
where
    S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
    E: Display + Send,
{
    let (mut ws_sink, mut ws_stream) = ws.split();

    // 1. Sample initial capacity + capabilities and send Protocol v2 Hello.
    let initial_cap = metrics.sample_capacity(config.max_vms).await;
    let initial_caps = metrics.probe_capabilities().await;
    let update_report = match hooks.boot_update_report().await {
        Some(report) => Some(report),
        None => config.update_report.clone(),
    };
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: config.node_id.clone(),
        node_name: config.node_name.clone(),
        node_version: config.node_version.clone(),
        provider: provider.kind(),
        arch: config.arch.clone(),
        supported_os: config.supported_os.clone(),
        capabilities: initial_caps,
        capacity: initial_cap,
        target_triple: config.target_triple.clone(),
        boot_id: Some(config.boot_id.clone()),
        min_protocol_version: Some(config.min_protocol_version),
        max_protocol_version: Some(config.max_protocol_version),
        update_report,
    };
    let hello_json = serde_json::to_string(&hello).map_err(|e| format!("encode Hello: {e}"))?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, ws_sink.send(WsFrame::Text(hello_json)))
        .await
        .map_err(|_| "timed out sending Hello".to_owned())?
        .map_err(|e| format!("send Hello: {e}"))?;

    // 2. Wait for Welcome (15s bound).
    let welcome = match tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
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
        effective_max_vms,
        memory_reserve_mib,
        artifact_chunk_bytes,
        artifact_storage_origin,
        controller_version,
        update_only,
    } = welcome
    else {
        let err = "first server message was not Welcome".to_owned();
        hooks.on_connect_error(false, &err).await;
        return Err(err);
    };
    let min_supported = config.min_protocol_version.max(MIN_UPDATE_PROTOCOL_VERSION);
    let max_supported = config.max_protocol_version.min(PROTOCOL_VERSION);
    if protocol_version < min_supported || protocol_version > max_supported {
        let err = format!(
            "protocol version mismatch: server={protocol_version}, supported={min_supported}..={max_supported}"
        );
        hooks.on_connect_error(false, &err).await;
        return Err(err);
    }

    let welcome_info = WelcomeInfo {
        labd_instance_id,
        effective_max_vms,
        memory_reserve_mib,
        artifact_chunk_bytes,
        artifact_storage_origin,
    };

    if update_only {
        // Version-skew recovery mode: keep hypervisor provider ADR-0003 gated by skipping
        // `on_welcome` and notifying `on_welcome_update_only` instead.
        if let Err(e) = hooks
            .on_welcome_update_only(protocol_version, controller_version.as_deref())
            .await
        {
            let err = format!("on_welcome_update_only failed: {}", e.message);
            hooks.on_connect_error(false, &err).await;
            return Err(err);
        }
    } else {
        // ADR-0003 startup invariant: bind ownership/storage context before admitting any RPCs.
        if let Err(e) = hooks.on_welcome(&welcome_info).await {
            let err = format!("on_welcome initialization failed: {}", e.message);
            hooks.on_connect_error(false, &err).await;
            return Err(err);
        }
    }

    tracing::info!(
        node_id = %config.node_id,
        labd_instance_id = %welcome_info.labd_instance_id,
        effective_max_vms = ?welcome_info.effective_max_vms,
        protocol_version,
        controller_version = ?controller_version,
        update_only,
        "Protocol v2 handshake complete"
    );

    let session_cancel = CancellationToken::new();
    let (control_tx, mut control_rx) = mpsc::channel::<WsFrame>(CONTROL_CAP);
    let (data_tx, mut data_rx) = mpsc::channel::<WsFrame>(DATA_CAP);
    let outbound = NodeOutbound {
        control: control_tx.clone(),
        data: data_tx,
    };
    let streams: NodeStreamMap = Arc::new(Mutex::new(HashMap::new()));
    let active_rpcs: ActiveRpcMap = Arc::new(Mutex::new(HashMap::new()));
    let credit_window = config.stream_credit_window.max(1);
    let heartbeat_interval = config.heartbeat_interval;
    let liveness_timeout = config.liveness_timeout;

    // 3a. Lightweight WS Ping loop on the high-priority control lane so slow metrics or bulk
    // streams never starve server/node liveness checks.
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
                        if ping_tx.send(WsFrame::Ping(Bytes::new())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 3b. Decoupled background capacity + capability probe task. Bounding each sample by
    // `heartbeat_interval` guarantees slow hypervisor/disk I/O never stalls heartbeats or pings.
    {
        let hb_tx = control_tx.clone();
        let hb_metrics = metrics.clone();
        let hb_cancel = session_cancel.clone();
        let eff_max = welcome_info.effective_max_vms;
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
                            res = tokio::time::timeout(heartbeat_interval, async {
                                let capacity = hb_metrics.sample_capacity(eff_max).await;
                                let capabilities = hb_metrics.probe_capabilities().await;
                                (capacity, capabilities)
                            }) => res,
                        };
                        match sample {
                            Ok((capacity, capabilities)) => {
                                if send_json(
                                    &hb_tx,
                                    &NodeMessage::Heartbeat {
                                        capacity,
                                        capabilities,
                                    },
                                )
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

    // 4. Priority control lane writer + non-blocking inbound reader + 75s liveness watchdog.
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
            let is_close = matches!(&frame, WsFrame::Close(_));
            if let Err(e) = ws_sink.send(frame).await {
                return Err(format!("outbound send error: {e}"));
            }
            if is_close {
                let _ = ws_sink.flush().await;
                return Ok(true);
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
                    break Ok(false);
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
                                        update_only,
                                        &outbound,
                                        provider,
                                        console_dialer,
                                        hooks,
                                        &config.staging_dir,
                                        credit_window,
                                        &streams,
                                        &active_rpcs,
                                        &session_cancel,
                                    );
                                }
                                WsFrame::Binary(bytes) => {
                                    handle_server_binary(&bytes, credit_window, &streams, &control_tx);
                                }
                                WsFrame::Ping(p) => {
                                    // Never await send() inline inside reader_fut (§3.1).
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

    if matches!(result, Ok(false)) {
        let _ = tokio::time::timeout(
            CLOSE_SEND_TIMEOUT,
            ws_sink.send(WsFrame::Close(Some("node shutting down".into()))),
        )
        .await;
    }

    session_cancel.cancel();
    for (_, tok) in lock_unpoison(&active_rpcs).drain() {
        tok.cancel();
    }
    for (_, slot) in lock_unpoison(&streams).drain() {
        slot.send_credits.close();
        let _ = slot.in_tx.send(NodeStreamInbound::Close);
    }
    result.map(|_| ())
}

/// Synchronous, non-blocking zero-copy binary frame router on the worker side.
fn handle_server_binary(
    bytes: &Bytes,
    credit_window: u32,
    streams: &NodeStreamMap,
    control_tx: &mpsc::Sender<WsFrame>,
) {
    let Some((stream_id, payload)) = decode_stream_frame(bytes) else {
        tracing::warn!(len = bytes.len(), "ignoring short binary frame from server");
        return;
    };
    if payload.is_empty() {
        return;
    }
    let payload_len = payload.len() as u64;
    let max_buffered = u64::from(credit_window).saturating_add(MAX_STREAM_CHUNK_BYTES as u64);

    let target = lock_unpoison(streams)
        .get(&stream_id)
        .map(|s| (s.in_tx.clone(), s.inbound_queued.clone()));
    let Some((tx, queued)) = target else {
        return;
    };

    let new_queued = queued.fetch_add(payload_len, Ordering::AcqRel) + payload_len;
    if new_queued > max_buffered {
        tracing::warn!(
            stream_id,
            queued = new_queued,
            max_buffered,
            "closing server stream that exceeded per-stream credit window"
        );
        if let Some(slot) = lock_unpoison(streams).remove(&stream_id) {
            slot.send_credits.close();
            let _ = slot.in_tx.send(NodeStreamInbound::Close);
        }
        try_send_json(
            control_tx,
            &NodeMessage::StreamClose {
                stream_id,
                bytes_transferred: None,
                error: Some(RpcError::invalid(
                    "Controller exceeded per-stream credit window",
                    None,
                )),
            },
        );
        return;
    }

    if tx.send(NodeStreamInbound::Data(payload)).is_err() {
        lock_unpoison(streams).remove(&stream_id);
    }
}

/// Synchronous, non-blocking server text frame handler called from `reader_fut`.
#[expect(
    clippy::too_many_arguments,
    reason = "inbound frame dispatcher keeps session maps, provider, hooks, dialer, and cancellation handles explicit"
)]
fn handle_server_text(
    text: &str,
    update_only: bool,
    outbound: &NodeOutbound,
    provider: &Arc<dyn Provider>,
    console_dialer: &Arc<dyn ConsoleDialer>,
    hooks: &Arc<dyn NodeHooks>,
    staging_dir: &std::path::Path,
    credit_window: u32,
    streams: &NodeStreamMap,
    active_rpcs: &ActiveRpcMap,
    session_cancel: &CancellationToken,
) {
    let msg = match serde_json::from_str::<NodeMessage>(text) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "ignoring malformed server message");
            return;
        }
    };

    match msg {
        NodeMessage::RpcRequest { id, timeout_ms, op } => {
            if update_only && !op.allowed_in_update_only() {
                try_send_json(
                    &outbound.control,
                    &NodeMessage::RpcResponse {
                        id,
                        result: Err(RpcError::unsupported(
                            format!(
                                "Operation '{}' is disabled while worker is in update-only recovery mode",
                                op.op_name()
                            ),
                            Some("Complete the pending worker update first."),
                        )),
                    },
                );
                return;
            }
            let rpc_cancel = session_cancel.child_token();
            lock_unpoison(active_rpcs).insert(id, rpc_cancel.clone());
            let tx = outbound.control.clone();
            let provider = provider.clone();
            let hooks = hooks.clone();
            let active_rpcs = active_rpcs.clone();
            let sess_cancel = session_cancel.clone();
            tokio::spawn(async move {
                let op_name = op.op_name();
                let started = Instant::now();
                let ctx = super::RpcContext::new(id, tx.clone(), rpc_cancel.clone());
                let fut = async {
                    let inner = dispatch_rpc(provider.as_ref(), hooks.as_ref(), op, &ctx);
                    if timeout_ms > 0 {
                        match tokio::time::timeout(Duration::from_millis(timeout_ms), inner).await {
                            Ok(r) => r,
                            Err(_) => Err(RpcError::timeout(
                                format!("RPC {op_name} timed out on worker"),
                                None,
                            )),
                        }
                    } else {
                        inner.await
                    }
                };
                tokio::pin!(fut);
                let result = tokio::select! {
                    res = &mut fut => res,
                    () = rpc_cancel.cancelled() => {
                        // Allow cooperative handlers observing `ctx.cancel_token()` to finish
                        // async cleanup before dropping non-cooperative futures.
                        tokio::select! {
                            () = sess_cancel.cancelled() => Err(RpcError::cancelled("RPC cancelled")),
                            grace = tokio::time::timeout(Duration::from_secs(5), &mut fut) => {
                                match grace {
                                    Ok(res) => res,
                                    Err(_) => Err(RpcError::cancelled("RPC cancelled")),
                                }
                            }
                        }
                    }
                };
                lock_unpoison(&active_rpcs).remove(&id);
                let will_restart = matches!(
                    &result,
                    Ok(NodeRpcResult::UpdateApplying(ack)) if ack.will_restart
                );
                tracing::debug!(
                    rpc_id = id,
                    op = op_name,
                    ok = result.is_ok(),
                    will_restart,
                    elapsed_ms = started.elapsed().as_millis(),
                    "completed worker RPC"
                );
                let _ = send_json(&tx, &NodeMessage::RpcResponse { id, result }).await;
                if will_restart {
                    // Enqueue Close behind RpcResponse on the FIFO control lane so writer_fut
                    // flushes UpdateApplying to the controller before cleanly closing the socket.
                    let _ = tx
                        .send(WsFrame::Close(Some("applying update".into())))
                        .await;
                }
            });
        }
        NodeMessage::RpcCancel { id } => {
            if let Some(tok) = lock_unpoison(active_rpcs).get(&id) {
                tok.cancel();
            }
        }
        NodeMessage::StreamOpen { stream_id, target } => {
            if update_only {
                try_send_json(
                    &outbound.control,
                    &NodeMessage::StreamClose {
                        stream_id,
                        bytes_transferred: None,
                        error: Some(RpcError::unsupported(
                            "Streams are disabled while worker is in update-only recovery mode",
                            Some("Complete the pending worker update first."),
                        )),
                    },
                );
                return;
            }
            let (in_tx, in_rx) = mpsc::unbounded_channel();
            let send_credits = Arc::new(Semaphore::new(credit_window as usize));
            let inbound_queued = Arc::new(AtomicU64::new(0));
            lock_unpoison(streams).insert(
                stream_id,
                NodeStreamSlot {
                    in_tx,
                    send_credits: send_credits.clone(),
                    inbound_queued: inbound_queued.clone(),
                    fin_seen: false,
                },
            );
            let out = outbound.clone();
            let provider = provider.clone();
            let dialer = console_dialer.clone();
            let staging = staging_dir.to_path_buf();
            let streams_map = streams.clone();
            let cancel = session_cancel.clone();
            tokio::spawn(async move {
                handle_stream(
                    stream_id,
                    target,
                    in_rx,
                    out,
                    send_credits,
                    inbound_queued,
                    credit_window,
                    provider,
                    dialer,
                    staging,
                    cancel,
                )
                .await;
                if let Some(slot) = lock_unpoison(&streams_map).remove(&stream_id) {
                    slot.send_credits.close();
                }
            });
        }
        NodeMessage::StreamCredit { stream_id, bytes } => {
            let credits = lock_unpoison(streams)
                .get(&stream_id)
                .map(|s| s.send_credits.clone());
            if let Some(credits) = credits {
                add_bounded_credits(&credits, bytes, credit_window);
            }
        }
        NodeMessage::StreamFin { stream_id } => {
            let tx = {
                let mut guard = lock_unpoison(streams);
                guard.get_mut(&stream_id).and_then(|s| {
                    if s.fin_seen {
                        None
                    } else {
                        s.fin_seen = true;
                        Some(s.in_tx.clone())
                    }
                })
            };
            if let Some(tx) = tx
                && tx.send(NodeStreamInbound::Fin).is_err()
            {
                lock_unpoison(streams).remove(&stream_id);
            }
        }
        NodeMessage::StreamClose { stream_id, .. } => {
            if let Some(slot) = lock_unpoison(streams).remove(&stream_id) {
                slot.send_credits.close();
                let _ = slot.in_tx.send(NodeStreamInbound::Close);
            }
        }
        other => {
            tracing::debug!(?other, "ignoring unexpected server control message");
        }
    }
}
