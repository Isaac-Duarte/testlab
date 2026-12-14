//! Symmetric Protocol v2 WebSocket stream multiplexer, dual-lane priority writer, handshake
//! reader, and per-stream credit-window flow control shared between `lab-node` (controller) and
//! `lab-node-worker` (worker).

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    MAX_STREAM_CHUNK_BYTES, NodeMessage, RpcError, WsFrame, decode_stream_frame,
    encode_stream_frame,
};
use crate::util::{
    SendJsonError, add_bounded_credits, lock_unpoison, saturating_sub_atomic, send_json,
    try_send_json,
};

/// Inbound event delivered to a multiplexed stream consumer.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Zero-copy binary payload chunk belonging to this stream.
    Data(Bytes),
    /// Peer signaled half-close (`StreamFin`).
    Fin,
    /// Stream reached terminal close (either cleanly or with an error).
    Close {
        bytes_transferred: Option<u64>,
        error: Option<RpcError>,
    },
}

/// Dual-lane outbound WebSocket frame channels prioritizing control messages over bulk data.
#[derive(Clone)]
pub struct OutboundLanes {
    /// High-priority control lane (`Ping`, `Pong`, `Rpc*`, `StreamCredit`, error `StreamClose`).
    pub control: mpsc::Sender<WsFrame>,
    /// Bulk data lane (binary stream chunks, clean `StreamFin`, clean `StreamClose`).
    pub data: mpsc::Sender<WsFrame>,
}

/// Internal per-stream routing & flow-control slot stored inside [`MuxStreamTable`].
pub struct MuxStreamSlot {
    pub ready_tx: Option<oneshot::Sender<Result<(), RpcError>>>,
    pub events_tx: mpsc::UnboundedSender<StreamEvent>,
    pub send_credits: Arc<Semaphore>,
    pub inbound_queued: Arc<AtomicU64>,
    pub fin_seen: bool,
}

/// Thread-safe table of active multiplexed binary streams with symmetric credit-window enforcement.
#[derive(Clone, Default)]
pub struct MuxStreamTable {
    inner: Arc<Mutex<HashMap<u32, MuxStreamSlot>>>,
}

/// Handles returned when registering a new stream in [`MuxStreamTable`].
pub struct RegisteredStream {
    pub events_rx: mpsc::UnboundedReceiver<StreamEvent>,
    pub send_credits: Arc<Semaphore>,
    pub inbound_queued: Arc<AtomicU64>,
    pub ready_rx: Option<oneshot::Receiver<Result<(), RpcError>>>,
}

impl MuxStreamTable {
    /// Create an empty stream table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently registered active streams.
    #[must_use]
    pub fn len(&self) -> usize {
        lock_unpoison(&self.inner).len()
    }

    /// Returns `true` when no streams are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock_unpoison(&self.inner).is_empty()
    }

    /// Register a new stream with an initial `credit_window` and optional readiness oneshot.
    pub fn register(
        &self,
        stream_id: u32,
        credit_window: u32,
        with_ready: bool,
    ) -> RegisteredStream {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = if with_ready {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let send_credits = Arc::new(Semaphore::new(credit_window.max(1) as usize));
        let inbound_queued = Arc::new(AtomicU64::new(0));
        lock_unpoison(&self.inner).insert(
            stream_id,
            MuxStreamSlot {
                ready_tx,
                events_tx,
                send_credits: send_credits.clone(),
                inbound_queued: inbound_queued.clone(),
                fin_seen: false,
            },
        );
        RegisteredStream {
            events_rx,
            send_credits,
            inbound_queued,
            ready_rx,
        }
    }

    /// Remove a stream slot and close its send-credit semaphore.
    pub fn remove_and_close(&self, stream_id: u32) -> Option<MuxStreamSlot> {
        let slot = lock_unpoison(&self.inner).remove(&stream_id)?;
        slot.send_credits.close();
        Some(slot)
    }

    /// Handle an inbound `StreamReady` control message.
    pub fn on_ready(&self, stream_id: u32) {
        if let Some(slot) = lock_unpoison(&self.inner).get_mut(&stream_id)
            && let Some(ready) = slot.ready_tx.take()
        {
            let _ = ready.send(Ok(()));
        }
    }

    /// Handle an inbound `StreamCredit` replenishment message.
    pub fn on_credit(&self, stream_id: u32, bytes: u32, credit_window: u32) {
        let credits = lock_unpoison(&self.inner)
            .get(&stream_id)
            .map(|s| s.send_credits.clone());
        if let Some(credits) = credits {
            add_bounded_credits(&credits, bytes, credit_window);
        }
    }

    /// Handle an inbound `StreamFin` half-close message (idempotent per stream).
    pub fn on_fin(&self, stream_id: u32) {
        let tx = {
            let mut guard = lock_unpoison(&self.inner);
            guard.get_mut(&stream_id).and_then(|s| {
                if s.fin_seen {
                    None
                } else {
                    s.fin_seen = true;
                    Some(s.events_tx.clone())
                }
            })
        };
        if let Some(tx) = tx
            && tx.send(StreamEvent::Fin).is_err()
        {
            lock_unpoison(&self.inner).remove(&stream_id);
        }
    }

    /// Handle an inbound `StreamClose` terminal message.
    pub fn on_close(
        &self,
        stream_id: u32,
        bytes_transferred: Option<u64>,
        error: Option<RpcError>,
    ) {
        if let Some(mut slot) = self.remove_and_close(stream_id) {
            if let Some(ready) = slot.ready_tx.take() {
                let err = error
                    .clone()
                    .unwrap_or_else(|| RpcError::backend("Stream closed before ready", None));
                let _ = ready.send(Err(err));
            }
            let _ = slot.events_tx.send(StreamEvent::Close {
                bytes_transferred,
                error,
            });
        }
    }

    /// Fail/close all active streams during session teardown.
    pub fn fail_all(&self, error: Option<&RpcError>) {
        let mut guard = lock_unpoison(&self.inner);
        for (_, mut slot) in guard.drain() {
            slot.send_credits.close();
            if let Some(ready) = slot.ready_tx.take() {
                let err = error
                    .cloned()
                    .unwrap_or_else(|| RpcError::backend("Session closed", None));
                let _ = ready.send(Err(err));
            }
            let _ = slot.events_tx.send(StreamEvent::Close {
                bytes_transferred: None,
                error: error.cloned(),
            });
        }
    }

    /// Synchronous, non-blocking zero-copy binary frame router enforcing per-stream credit bounds.
    ///
    /// Returns `Some(stream_id)` if a stream exceeded its credit window and was closed.
    pub fn route_binary(
        &self,
        bytes: &Bytes,
        credit_window: u32,
        control_tx: &mpsc::Sender<WsFrame>,
        overflow_msg: &str,
    ) -> Option<u32> {
        let (stream_id, payload) = decode_stream_frame(bytes)?;
        if payload.is_empty() {
            return None;
        }
        let payload_len = payload.len() as u64;
        let max_buffered = u64::from(credit_window).saturating_add(MAX_STREAM_CHUNK_BYTES as u64);

        let (tx, queued) = lock_unpoison(&self.inner)
            .get(&stream_id)
            .map(|s| (s.events_tx.clone(), s.inbound_queued.clone()))?;

        let new_queued = queued.fetch_add(payload_len, Ordering::AcqRel) + payload_len;
        if new_queued > max_buffered {
            let err = RpcError::invalid(overflow_msg, None);
            if let Some(slot) = self.remove_and_close(stream_id) {
                let _ = slot.events_tx.send(StreamEvent::Close {
                    bytes_transferred: None,
                    error: Some(err.clone()),
                });
            }
            try_send_json(
                control_tx,
                &NodeMessage::StreamClose {
                    stream_id,
                    bytes_transferred: None,
                    error: Some(err),
                },
            );
            return Some(stream_id);
        }

        if tx.send(StreamEvent::Data(payload)).is_err() {
            lock_unpoison(&self.inner).remove(&stream_id);
        }
        None
    }
}

/// Wait up to `timeout` for the initial JSON handshake text frame (`Hello` or `Welcome`),
/// responding to WebSocket `Ping` frames along the way.
pub async fn read_handshake_text<Si, St, E>(
    ws_sink: &mut Si,
    ws_stream: &mut St,
    timeout: Duration,
    label: &str,
) -> Result<String, HandshakeReadError>
where
    Si: Sink<WsFrame, Error = E> + Unpin,
    St: Stream<Item = Result<WsFrame, E>> + Unpin,
    E: Display,
{
    match tokio::time::timeout(timeout, async {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(WsFrame::Text(t)) => return Ok(t),
                Ok(WsFrame::Ping(p)) => {
                    let _ = ws_sink.send(WsFrame::Pong(p)).await;
                }
                Ok(WsFrame::Pong(_)) => {}
                Ok(WsFrame::Close(reason)) => {
                    return Err(HandshakeReadError::Protocol(format!(
                        "closed before {label}: {}",
                        reason.unwrap_or_else(|| "normal".into())
                    )));
                }
                Ok(WsFrame::Binary(_)) => {
                    return Err(HandshakeReadError::Protocol(format!(
                        "unexpected binary frame before {label}"
                    )));
                }
                Err(e) => {
                    return Err(HandshakeReadError::Protocol(format!(
                        "read error before {label}: {e}"
                    )));
                }
            }
        }
        Err(HandshakeReadError::Protocol(format!(
            "stream ended before {label}"
        )))
    })
    .await
    {
        Ok(res) => res,
        Err(_) => Err(HandshakeReadError::Timeout),
    }
}

/// Failure category returned by [`read_handshake_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeReadError {
    /// Timed out waiting for the initial handshake text frame.
    Timeout,
    /// Transport error, unexpected binary frame, or premature close/EOF.
    Protocol(String),
}

/// Outcome of the prioritized dual-lane WebSocket writer loop ([`run_priority_writer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterExit {
    /// Cleanly flushed an outbound `WsFrame::Close` frame when `stop_on_close` was enabled.
    CleanClose,
    /// Outbound channel closed or underlying WebSocket sink returned an error.
    Error(String),
}

/// Drain `control_rx` strictly ahead of `data_rx` (`biased;`) into `ws_sink`.
pub async fn run_priority_writer<Si, E>(
    ws_sink: &mut Si,
    control_rx: &mut mpsc::Receiver<WsFrame>,
    data_rx: &mut mpsc::Receiver<WsFrame>,
    stop_on_close: bool,
) -> WriterExit
where
    Si: Sink<WsFrame, Error = E> + Unpin,
    E: Display,
{
    loop {
        let frame = tokio::select! {
            biased;
            ctrl = control_rx.recv() => match ctrl {
                Some(f) => f,
                None => return WriterExit::Error("outbound control channel closed".into()),
            },
            data = data_rx.recv() => match data {
                Some(f) => f,
                None => return WriterExit::Error("outbound data channel closed".into()),
            },
        };
        let is_close = stop_on_close && matches!(&frame, WsFrame::Close(_));
        if let Err(e) = ws_sink.send(frame).await {
            return WriterExit::Error(format!("outbound send error: {e}"));
        }
        if is_close {
            let _ = ws_sink.flush().await;
            return WriterExit::CleanClose;
        }
    }
}

/// Returned when a multiplexed stream operation is interrupted by cancellation or a closed lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxClosed;

/// Send `payload` on `stream_id` in chunks bounded by `min(MAX_STREAM_CHUNK_BYTES, credit_window)`,
/// acquiring per-stream send credits and channel capacity in a cancel-safe order.
pub async fn send_credited_chunk(
    stream_id: u32,
    payload: &[u8],
    send_credits: &Semaphore,
    credit_window: u32,
    data_tx: &mpsc::Sender<WsFrame>,
    cancel: Option<&CancellationToken>,
) -> Result<(), MuxClosed> {
    let max_piece = MAX_STREAM_CHUNK_BYTES.min(credit_window as usize).max(1);
    for piece in payload.chunks(max_piece) {
        let need = u32::try_from(piece.len()).unwrap_or(u32::MAX);
        let credit_permit = match cancel {
            Some(tok) => tokio::select! {
                () = tok.cancelled() => return Err(MuxClosed),
                res = send_credits.acquire_many(need) => res.map_err(|_| MuxClosed)?,
            },
            None => send_credits
                .acquire_many(need)
                .await
                .map_err(|_| MuxClosed)?,
        };
        let tx_permit = match cancel {
            Some(tok) => tokio::select! {
                () = tok.cancelled() => return Err(MuxClosed),
                res = data_tx.reserve() => res.map_err(|_| MuxClosed)?,
            },
            None => data_tx.reserve().await.map_err(|_| MuxClosed)?,
        };

        let frame = encode_stream_frame(stream_id, piece);
        credit_permit.forget();
        tx_permit.send(WsFrame::Binary(frame));
    }
    Ok(())
}

/// Non-blocking replenishment of `unacked_rx_bytes` via `StreamCredit` frames on `control_tx`.
pub fn try_flush_rx_credits(
    stream_id: u32,
    unacked_rx_bytes: &mut u64,
    control_tx: &mpsc::Sender<WsFrame>,
) {
    while *unacked_rx_bytes > 0 {
        let Ok(permit) = control_tx.try_reserve() else {
            break;
        };
        let grant = u32::try_from(*unacked_rx_bytes).unwrap_or(u32::MAX);
        let msg = NodeMessage::StreamCredit {
            stream_id,
            bytes: grant,
        };
        let Ok(text) = serde_json::to_string(&msg) else {
            break;
        };
        *unacked_rx_bytes -= u64::from(grant);
        permit.send(WsFrame::Text(text));
    }
}

/// Cancel-safe async replenishment of `unacked_rx_bytes` via `StreamCredit` frames on `control_tx`.
pub async fn flush_rx_credits(
    stream_id: u32,
    unacked_rx_bytes: &mut u64,
    control_tx: &mpsc::Sender<WsFrame>,
    cancel: Option<&CancellationToken>,
) -> Result<(), MuxClosed> {
    while *unacked_rx_bytes > 0 {
        let permit = match cancel {
            Some(tok) => tokio::select! {
                () = tok.cancelled() => return Err(MuxClosed),
                res = control_tx.reserve() => res.map_err(|_| MuxClosed)?,
            },
            None => control_tx.reserve().await.map_err(|_| MuxClosed)?,
        };
        let grant = u32::try_from(*unacked_rx_bytes).unwrap_or(u32::MAX);
        let msg = NodeMessage::StreamCredit {
            stream_id,
            bytes: grant,
        };
        let text = serde_json::to_string(&msg).map_err(|_| MuxClosed)?;
        *unacked_rx_bytes -= u64::from(grant);
        permit.send(WsFrame::Text(text));
    }
    Ok(())
}

/// Record `len` consumed inbound bytes and replenish peer credits once `>= credit_window / 4`.
pub async fn account_and_replenish_rx(
    stream_id: u32,
    len: u64,
    inbound_queued: &AtomicU64,
    unacked_rx_bytes: &mut u64,
    credit_window: u32,
    control_tx: &mpsc::Sender<WsFrame>,
    cancel: &CancellationToken,
) -> Result<(), MuxClosed> {
    saturating_sub_atomic(inbound_queued, len);
    *unacked_rx_bytes = unacked_rx_bytes.saturating_add(len);
    let threshold = (u64::from(credit_window) / 4).max(1);
    if *unacked_rx_bytes >= threshold {
        flush_rx_credits(stream_id, unacked_rx_bytes, control_tx, Some(cancel)).await?;
    }
    Ok(())
}

/// Send a `NodeMessage::StreamClose` frame on `tx`.
pub async fn send_stream_close(
    tx: &mpsc::Sender<WsFrame>,
    stream_id: u32,
    bytes_transferred: Option<u64>,
    error: Option<RpcError>,
) -> Result<(), SendJsonError> {
    send_json(
        tx,
        &NodeMessage::StreamClose {
            stream_id,
            bytes_transferred,
            error,
        },
    )
    .await
}

/// In-memory duplex [`WsFrame`] transport backed by unbounded Tokio channels (for loopback/unit tests).
#[derive(Debug)]
pub struct ChannelWs {
    tx: mpsc::UnboundedSender<WsFrame>,
    rx: mpsc::UnboundedReceiver<WsFrame>,
}

/// Create a connected pair of in-memory [`ChannelWs`] endpoints.
#[must_use]
pub fn channel_ws_pair() -> (ChannelWs, ChannelWs) {
    let (tx1, rx1) = mpsc::unbounded_channel();
    let (tx2, rx2) = mpsc::unbounded_channel();
    (
        ChannelWs { tx: tx1, rx: rx2 },
        ChannelWs { tx: tx2, rx: rx1 },
    )
}

impl Stream for ChannelWs {
    type Item = Result<WsFrame, &'static str>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
    }
}

impl Sink<WsFrame> for ChannelWs {
    type Error = &'static str;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn start_send(self: std::pin::Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
        self.tx.send(item).map_err(|_| "closed")
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}
