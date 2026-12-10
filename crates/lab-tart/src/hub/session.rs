//! WebSocket session lifecycle (`accept_session`), handshake, frame routing, and liveness
//! supervision for [`NodeHub`].

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use lab_core::NodeStatus;
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    ActiveSession, NodeHub, OUTBOUND_QUEUE_CAP, StreamEvent, lock_unpoison, write_unpoison,
};
use crate::protocol::{NodeMessage, PROTOCOL_VERSION, RpcError, WsFrame, decode_stream_frame};

impl NodeHub {
    /// Run a full WebSocket session lifecycle for an authenticated remote node.
    ///
    /// Performs the `Hello` / `Welcome` handshake, atomically replaces any prior session for
    /// this node, routes RPC responses and binary stream frames, enforces liveness timeouts,
    /// and cleans up cleanly on disconnect or `shutdown`.
    pub async fn accept_session<S, E>(
        &self,
        ws: S,
        shutdown: CancellationToken,
    ) -> Result<(), String>
    where
        S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
        E: Display + Send,
    {
        let (mut ws_sink, mut ws_stream) = ws.split();

        // 1. Wait for Hello handshake (15s bound so idle un-handshaked sockets cannot linger).
        let hello = match tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(item) = ws_stream.next().await {
                match item {
                    Ok(WsFrame::Text(t)) => return Ok(t),
                    Ok(WsFrame::Ping(p)) => {
                        let _ = ws_sink.send(WsFrame::Pong(p)).await;
                    }
                    Ok(WsFrame::Pong(_)) => {}
                    Ok(WsFrame::Close(_)) => return Err("closed before Hello".to_owned()),
                    Ok(WsFrame::Binary(_)) => {
                        return Err("unexpected binary frame before Hello".to_owned());
                    }
                    Err(e) => return Err(format!("read error before Hello: {e}")),
                }
            }
            Err("stream ended before Hello".to_owned())
        })
        .await
        {
            Ok(Ok(text)) => serde_json::from_str::<NodeMessage>(&text)
                .map_err(|e| format!("invalid Hello JSON: {e}"))?,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                let _ = ws_sink
                    .send(WsFrame::Close(Some("handshake timeout".into())))
                    .await;
                return Err("Hello handshake timed out".to_owned());
            }
        };

        let NodeMessage::Hello {
            protocol_version,
            node_id,
            node_name,
            version,
            capacity,
        } = hello
        else {
            let _ = ws_sink
                .send(WsFrame::Close(Some("expected Hello".into())))
                .await;
            return Err("first message was not Hello".to_owned());
        };

        if protocol_version != PROTOCOL_VERSION {
            let _ = ws_sink
                .send(WsFrame::Close(Some(format!(
                    "protocol version mismatch: expected {PROTOCOL_VERSION}, got {protocol_version}"
                ))))
                .await;
            return Err(format!(
                "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
            ));
        }
        if !node_id.is_empty() && node_id != self.config.node_id {
            let _ = ws_sink
                .send(WsFrame::Close(Some("node_id mismatch".into())))
                .await;
            return Err(format!(
                "node_id {node_id:?} does not match configured {:?}",
                self.config.node_id
            ));
        }

        // 2. Send Welcome before activating session in the hub.
        let welcome = NodeMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            labd_instance_id: self.config.labd_instance_id.clone(),
            max_vms: self.config.max_vms,
        };
        let welcome_json =
            serde_json::to_string(&welcome).map_err(|e| format!("encode Welcome: {e}"))?;
        ws_sink
            .send(WsFrame::Text(welcome_json))
            .await
            .map_err(|e| format!("send Welcome: {e}"))?;

        // 3. Register active session, atomically replacing any previous stale session.
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<WsFrame>(OUTBOUND_QUEUE_CAP);
        let session = ActiveSession {
            session_id,
            outbound_tx,
            pending_rpcs: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
            cancel: CancellationToken::new(),
        };

        let replaced = {
            let mut st = write_unpoison(&self.state);
            if !node_name.trim().is_empty() {
                node_name.trim().clone_into(&mut st.name);
            }
            st.status = NodeStatus::Online;
            st.version = Some(version.clone());
            st.last_seen_at = Some(OffsetDateTime::now_utc());
            st.capacity = Some(capacity);
            st.active.replace(session.clone())
        };
        if let Some(old) = replaced {
            tracing::info!(
                node_id = %self.config.node_id,
                old_session = old.session_id,
                new_session = session_id,
                "replacing previous Mac node session"
            );
            old.fail_all("Mac node reconnected on a new session");
        }
        tracing::info!(
            node_id = %self.config.node_id,
            version = %version,
            session_id,
            "Mac node connected"
        );

        // 4. Main bidirectional event loop with liveness timeout.
        let liveness = self.config.liveness_timeout;
        let mut last_activity = Instant::now();
        let tick = (liveness / 3).max(Duration::from_millis(50));
        let mut liveness_timer = tokio::time::interval(tick);
        liveness_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let disconnect_reason: String = loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = ws_sink.send(WsFrame::Close(Some("server shutting down".into()))).await;
                    break "server shutting down".to_owned();
                }
                () = session.cancel.cancelled() => {
                    let _ = ws_sink.send(WsFrame::Close(Some("replaced by newer session".into()))).await;
                    break "replaced by newer session".to_owned();
                }
                _ = liveness_timer.tick() => {
                    if last_activity.elapsed() >= liveness {
                        let _ = ws_sink.send(WsFrame::Close(Some("liveness timeout".into()))).await;
                        break format!("liveness timeout ({}s without frames)", liveness.as_secs());
                    }
                }
                Some(frame) = outbound_rx.recv() => {
                    if let Err(e) = ws_sink.send(frame).await {
                        break format!("outbound send error: {e}");
                    }
                }
                incoming = ws_stream.next() => {
                    match incoming {
                        Some(Ok(frame)) => {
                            last_activity = Instant::now();
                            self.touch_last_seen(session_id);
                            match frame {
                                WsFrame::Text(text) => {
                                    self.handle_text(&session, session_id, &text);
                                }
                                WsFrame::Binary(bytes) => {
                                    self.handle_binary(&session, &bytes);
                                }
                                WsFrame::Ping(payload) => {
                                    if let Err(e) = ws_sink.send(WsFrame::Pong(payload)).await {
                                        break format!("pong send error: {e}");
                                    }
                                }
                                WsFrame::Pong(_) => {}
                                WsFrame::Close(reason) => {
                                    break format!(
                                        "peer closed connection ({})",
                                        reason.unwrap_or_else(|| "normal".into())
                                    );
                                }
                            }
                        }
                        Some(Err(e)) => {
                            break format!("inbound read error: {e}");
                        }
                        None => {
                            break "WebSocket stream ended".to_owned();
                        }
                    }
                }
            }
        };

        // 5. Tear down this session cleanly without clobbering a newer replacement session.
        session.fail_all(&format!("Mac node disconnected: {disconnect_reason}"));
        let mut st = write_unpoison(&self.state);
        if st
            .active
            .as_ref()
            .is_some_and(|a| a.session_id == session_id)
        {
            st.active = None;
            st.status = NodeStatus::Offline;
            tracing::warn!(
                node_id = %self.config.node_id,
                session_id,
                reason = %disconnect_reason,
                "Mac node offline"
            );
        }
        Ok(())
    }

    fn touch_last_seen(&self, session_id: u64) {
        let mut s = write_unpoison(&self.state);
        if s.active
            .as_ref()
            .is_some_and(|a| a.session_id == session_id)
        {
            s.last_seen_at = Some(OffsetDateTime::now_utc());
        }
    }

    fn handle_text(&self, session: &ActiveSession, session_id: u64, text: &str) {
        let msg = match serde_json::from_str::<NodeMessage>(text) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(node_id = %self.config.node_id, error = %e, "ignoring malformed node message");
                return;
            }
        };
        match msg {
            NodeMessage::Heartbeat { capacity } => {
                let mut st = write_unpoison(&self.state);
                if st
                    .active
                    .as_ref()
                    .is_some_and(|a| a.session_id == session_id)
                {
                    st.capacity = Some(capacity);
                    st.last_seen_at = Some(OffsetDateTime::now_utc());
                }
            }
            NodeMessage::RpcResponse { id, result } => {
                if let Some(tx) = lock_unpoison(&session.pending_rpcs).remove(&id) {
                    let _ = tx.send(result);
                }
            }
            NodeMessage::StreamReady { stream_id } => {
                if let Some(slot) = lock_unpoison(&session.streams).get_mut(&stream_id)
                    && let Some(ready) = slot.ready_tx.take()
                {
                    let _ = ready.send(Ok(()));
                }
            }
            NodeMessage::StreamFin { stream_id } => {
                let tx = lock_unpoison(&session.streams)
                    .get(&stream_id)
                    .map(|s| s.events_tx.clone());
                if let Some(tx) = tx {
                    let _ = tx.try_send(StreamEvent::Fin);
                }
            }
            NodeMessage::StreamClose {
                stream_id,
                bytes_transferred,
                error,
            } => {
                if let Some(mut slot) = lock_unpoison(&session.streams).remove(&stream_id) {
                    if let Some(ready) = slot.ready_tx.take() {
                        let err = error.clone().unwrap_or_else(|| {
                            RpcError::backend("Stream closed before ready", None)
                        });
                        let _ = ready.send(Err(err));
                    }
                    let _ = slot.events_tx.try_send(StreamEvent::Close {
                        bytes_transferred,
                        error,
                    });
                }
            }
            other => {
                tracing::debug!(node_id = %self.config.node_id, ?other, "ignoring unexpected message from node");
            }
        }
    }

    fn handle_binary(&self, session: &ActiveSession, bytes: &[u8]) {
        let Some((stream_id, payload)) = decode_stream_frame(bytes) else {
            tracing::warn!(node_id = %self.config.node_id, len = bytes.len(), "ignoring short binary frame");
            return;
        };
        let tx = lock_unpoison(&session.streams)
            .get(&stream_id)
            .map(|s| s.events_tx.clone());
        if let Some(tx) = tx
            && tx.try_send(StreamEvent::Data(payload.to_vec())).is_err()
        {
            tracing::warn!(
                node_id = %self.config.node_id,
                stream_id,
                "dropping stream with saturated receiver"
            );
            lock_unpoison(&session.streams).remove(&stream_id);
        }
    }
}
