//! Worker-side Protocol v2 WebSocket session loop: `Hello`/`Welcome`, decoupled `Ping` and
//! `sample_capacity()` `Heartbeat` tasks, priority control lane (`biased;`), non-blocking WS
//! reader, per-stream credit flow control, 75s liveness watchdog, and cooperative `RpcCancel`.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::Provider;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::rpc::dispatch_rpc;
use super::streams::handle_stream;
use super::{
    ConsoleDialer, DoctorHook, NodeClientConfig, NodeHooks, NodeMetricsProbe, UpdateHook,
    WelcomeInfo,
};
use lab_node_proto::mux::{
    HandshakeReadError, MuxStreamTable, OutboundLanes, WriterExit, read_handshake_text,
    run_priority_writer,
};
use lab_node_proto::protocol::{
    HANDSHAKE_TIMEOUT, MIN_UPDATE_PROTOCOL_VERSION, NodeMessage, NodeRpcResult, PROTOCOL_VERSION,
    RpcError, WsFrame,
};
use lab_node_proto::util::{lock_unpoison, send_json, try_send_json};

const CONTROL_CAP: usize = 256;
const DATA_CAP: usize = 256;
const CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

type ActiveRpcMap = Arc<Mutex<HashMap<u64, CancellationToken>>>;

#[expect(
    clippy::too_many_arguments,
    reason = "session loop keeps transport, config, provider, metrics, dialer, optional hooks, and shutdown token explicit"
)]
pub(super) async fn run_session<S, E>(
    ws: S,
    config: &NodeClientConfig,
    provider: &Arc<dyn Provider>,
    metrics: &Arc<dyn NodeMetricsProbe>,
    console_dialer: &Arc<dyn ConsoleDialer>,
    hooks: &Arc<dyn NodeHooks>,
    doctor_hook: Option<&Arc<dyn DoctorHook>>,
    update_hook: Option<&Arc<dyn UpdateHook>>,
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
    let update_report = if let Some(upd) = update_hook {
        upd.boot_update_report().await
    } else {
        hooks.boot_update_report().await
    }
    .or_else(|| config.update_report.clone());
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
    let welcome =
        match read_handshake_text(&mut ws_sink, &mut ws_stream, HANDSHAKE_TIMEOUT, "Welcome").await
        {
            Ok(text) => serde_json::from_str::<NodeMessage>(&text)
                .map_err(|e| format!("invalid Welcome JSON: {e}"))?,
            Err(HandshakeReadError::Protocol(e)) => return Err(e),
            Err(HandshakeReadError::Timeout) => return Err("timed out waiting for Welcome".into()),
        };

    let notify_handshake_err = async |err: &str| {
        if let Some(upd) = update_hook {
            upd.on_connect_error(false, err).await;
        }
        hooks.on_connect_error(false, err).await;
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
        notify_handshake_err(&err).await;
        return Err(err);
    };
    let min_supported = config.min_protocol_version.max(MIN_UPDATE_PROTOCOL_VERSION);
    let max_supported = config.max_protocol_version.min(PROTOCOL_VERSION);
    if protocol_version < min_supported || protocol_version > max_supported {
        let err = format!(
            "protocol version mismatch: server={protocol_version}, supported={min_supported}..={max_supported}"
        );
        notify_handshake_err(&err).await;
        return Err(err);
    }

    let welcome_info = WelcomeInfo {
        labd_instance_id,
        effective_max_vms,
        memory_reserve_mib,
        artifact_chunk_bytes,
        artifact_storage_origin,
    };

    if let Some(upd) = update_hook {
        upd.on_welcome().await;
    }

    if update_only {
        // Version-skew recovery mode: keep hypervisor provider ADR-0003 gated by skipping
        // `on_welcome` and notifying `on_welcome_update_only` instead.
        if let Err(e) = hooks
            .on_welcome_update_only(protocol_version, controller_version.as_deref())
            .await
        {
            let err = format!("on_welcome_update_only failed: {}", e.message);
            notify_handshake_err(&err).await;
            return Err(err);
        }
    } else {
        // ADR-0003 startup invariant: bind ownership/storage context before admitting any RPCs.
        if let Err(e) = hooks.on_welcome(&welcome_info).await {
            let err = format!("on_welcome initialization failed: {}", e.message);
            notify_handshake_err(&err).await;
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
    let outbound = OutboundLanes {
        control: control_tx.clone(),
        data: data_tx,
    };
    let streams = MuxStreamTable::new();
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
        match run_priority_writer(&mut ws_sink, &mut control_rx, &mut data_rx, true).await {
            WriterExit::CleanClose => Ok(true),
            WriterExit::Error(e) => Err(e),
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
                                        doctor_hook,
                                        update_hook,
                                        &config.staging_dir,
                                        credit_window,
                                        &streams,
                                        &active_rpcs,
                                        &session_cancel,
                                    );
                                }
                                WsFrame::Binary(bytes) => {
                                    if let Some(stream_id) = streams.route_binary(
                                        &bytes,
                                        credit_window,
                                        &control_tx,
                                        "Controller exceeded per-stream credit window",
                                    ) {
                                        tracing::warn!(
                                            stream_id,
                                            "closing server stream that exceeded per-stream credit window"
                                        );
                                    }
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
    streams.fail_all(None);
    result.map(|_| ())
}

/// Synchronous, non-blocking server text frame handler called from `reader_fut`.
#[expect(
    clippy::too_many_arguments,
    reason = "inbound frame dispatcher keeps session maps, provider, hooks, dialer, and cancellation handles explicit"
)]
fn handle_server_text(
    text: &str,
    update_only: bool,
    outbound: &OutboundLanes,
    provider: &Arc<dyn Provider>,
    console_dialer: &Arc<dyn ConsoleDialer>,
    hooks: &Arc<dyn NodeHooks>,
    doctor_hook: Option<&Arc<dyn DoctorHook>>,
    update_hook: Option<&Arc<dyn UpdateHook>>,
    staging_dir: &std::path::Path,
    credit_window: u32,
    streams: &MuxStreamTable,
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
            let doctor_hook = doctor_hook.cloned();
            let update_hook = update_hook.cloned();
            let active_rpcs = active_rpcs.clone();
            let sess_cancel = session_cancel.clone();
            tokio::spawn(async move {
                let op_name = op.op_name();
                let started = Instant::now();
                let ctx = super::RpcContext::new(id, tx.clone(), rpc_cancel.clone());
                let fut = async {
                    let inner = dispatch_rpc(
                        provider.as_ref(),
                        hooks.as_ref(),
                        doctor_hook.as_deref(),
                        update_hook.as_deref(),
                        op,
                        &ctx,
                    );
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
            let reg = streams.register(stream_id, credit_window, false);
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
                    reg.events_rx,
                    out,
                    reg.send_credits,
                    reg.inbound_queued,
                    credit_window,
                    provider,
                    dialer,
                    staging,
                    cancel,
                )
                .await;
                let _ = streams_map.remove_and_close(stream_id);
            });
        }
        NodeMessage::StreamCredit { stream_id, bytes } => {
            streams.on_credit(stream_id, bytes, credit_window);
        }
        NodeMessage::StreamFin { stream_id } => streams.on_fin(stream_id),
        NodeMessage::StreamClose {
            stream_id,
            bytes_transferred,
            error,
        } => streams.on_close(stream_id, bytes_transferred, error),
        other => {
            tracing::debug!(?other, "ignoring unexpected server control message");
        }
    }
}
