//! Browser WebSocket ↔ guacd relay, speaking what guacamole-common-js's `WebSocketTunnel`
//! expects (it mirrors the Java `GuacamoleWebSocketTunnelEndpoint`):
//!
//! * The WebSocket subprotocol is `guacamole` (the server side must select it).
//! * The first message is `0.,36.<tunnel uuid>;`: the internal (empty) opcode carrying the
//!   tunnel's UUID; the client marks the tunnel open when it arrives.
//! * Every text frame holds whole instructions, never a partial one.
//! * The client sends `0.,4.ping,<timestamp>;` every 500 ms; the server echoes it back and
//!   never forwards internal instructions to guacd. The client gives up after 15 s without
//!   receiving anything.
//! * Closing: the close frame's reason is the Guacamole status code in decimal ("0" for a
//!   normal end), which the client turns into a `Guacamole.Status`.
//!
//! The relay itself is independent of any WebSocket library: it takes a [`Stream`] of
//! [`ClientFrame`]s and a [`Sink`] of [`ServerFrame`]s.

use std::future::Future;
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

use crate::handshake::GuacdSession;
use crate::protocol::{Instruction, LengthUnit, Parser};
use crate::status::Status;

/// The WebSocket subprotocol guacamole-common-js asks for.
pub const SUBPROTOCOL: &str = "guacamole";

/// A message from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame {
    Text(String),
    Binary,
    Close,
    /// WebSocket ping/pong: only proves the browser is alive.
    Other,
}

/// A message to the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerFrame {
    Text(String),
    Close { code: u16, reason: String },
}

impl ServerFrame {
    pub fn close(status: Status) -> Self {
        Self::Close {
            code: status.ws_code(),
            reason: status.ws_reason(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// The UUID announced to the browser in the first message.
    pub tunnel_id: Uuid,
    /// Close if the browser sends nothing for this long (it pings every 500 ms).
    pub client_idle: Duration,
    /// Close if guacd sends nothing for this long (it sends `nop` every 5 s at least).
    pub guacd_idle: Duration,
    /// How the browser counts element lengths ([`LengthUnit::Utf16`] for
    /// guacamole-common-js 1.5).
    pub client_lengths: LengthUnit,
    /// Batch guacd's instructions into text frames of about this many bytes.
    pub frame_bytes: usize,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            tunnel_id: Uuid::new_v4(),
            client_idle: Duration::from_secs(30),
            guacd_idle: Duration::from_secs(30),
            client_lengths: LengthUnit::Utf16,
            frame_bytes: 8192,
        }
    }
}

/// Why a relay ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndReason {
    /// The browser closed the WebSocket.
    ClientClosed,
    /// The browser sent `disconnect` (the user closed the console).
    ClientDisconnected,
    /// guacd ended the session (remote desktop went away, or after an `error`).
    GuacdClosed,
    ClientIdle,
    GuacdIdle,
    /// The caller's `stop` future fired (labd shutting down).
    Stopped,
    /// The browser sent something that isn't Guacamole protocol.
    ClientProtocol(String),
    GuacdProtocol(String),
    ClientIo(String),
    GuacdIo(String),
}

impl EndReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClientClosed => "client_closed",
            Self::ClientDisconnected => "client_disconnected",
            Self::GuacdClosed => "guacd_closed",
            Self::ClientIdle => "client_idle",
            Self::GuacdIdle => "guacd_idle",
            Self::Stopped => "stopped",
            Self::ClientProtocol(_) => "client_protocol_error",
            Self::GuacdProtocol(_) => "guacd_protocol_error",
            Self::ClientIo(_) => "client_io_error",
            Self::GuacdIo(_) => "guacd_io_error",
        }
    }

    /// The status the browser is told on close.
    fn status(&self) -> Status {
        match self {
            Self::ClientClosed | Self::ClientDisconnected | Self::GuacdClosed => Status::Success,
            Self::ClientIdle => Status::ClientTimeout,
            Self::GuacdIdle => Status::UpstreamTimeout,
            Self::Stopped => Status::ServerError,
            Self::ClientProtocol(_) => Status::ClientBadRequest,
            Self::GuacdProtocol(_) | Self::GuacdIo(_) => Status::UpstreamError,
            Self::ClientIo(_) => Status::ServerError,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RelayStats {
    pub end: EndReason,
    pub duration: Duration,
    pub to_client_bytes: u64,
    pub to_guacd_bytes: u64,
}

/// Tell a browser that's already upgraded why there will be no console: an `error`
/// instruction (shown by `Guacamole.Client.onerror`), then a close frame.
pub async fn reject<Tx>(tx: &mut Tx, status: Status, message: &str)
where
    Tx: Sink<ServerFrame> + Unpin,
{
    let err = Instruction::new("error", [message.to_owned(), status.code().to_string()]);
    let _ = tx
        .send(ServerFrame::Text(err.encode(LengthUnit::Utf16)))
        .await;
    let _ = tx.send(ServerFrame::close(status)).await;
    let _ = tx.close().await;
}

/// Relay until either side ends, a side goes idle, or `stop` resolves.
pub async fn relay<S, Rx, Tx, Stop>(
    session: GuacdSession<S>,
    mut rx: Rx,
    mut tx: Tx,
    cfg: &RelayConfig,
    stop: Stop,
) -> RelayStats
where
    S: AsyncRead + AsyncWrite + Unpin,
    Rx: Stream<Item = ClientFrame> + Unpin,
    Tx: Sink<ServerFrame> + Unpin,
    Tx::Error: std::fmt::Display,
    Stop: Future<Output = ()>,
{
    let started = Instant::now();
    let GuacdSession {
        stream: mut guacd,
        parser: mut from_guacd,
        connection_id,
        ..
    } = session;
    let mut from_client = Parser::new(cfg.client_lengths);
    let unit = cfg.client_lengths;
    let (mut to_client_bytes, mut to_guacd_bytes) = (0u64, 0u64);

    // Tunnel UUID first, then guacd's `ready` (ignored by Guacamole.Client, but handy for
    // anyone debugging the tunnel), then whatever guacd sent right after `ready`.
    let mut out = Instruction::new("", [cfg.tunnel_id.to_string()]).encode(unit);
    Instruction::new("ready", [connection_id]).encode_into(&mut out, unit);
    let first = drain(&mut from_guacd, &mut out, unit, usize::MAX);

    // A `disconnect` from either side ends the session right away: guacd keeps the TCP
    // connection open after its side has ended until the client writes or hangs up (its
    // parent process relays each user over a socketpair), so EOF can't be relied on.
    let end = 'relay: {
        let first = match first {
            Ok(d) => d,
            Err(e) => break 'relay EndReason::GuacdProtocol(e),
        };
        to_client_bytes += out.len() as u64;
        if let Err(e) = tx.send(ServerFrame::Text(out)).await {
            break 'relay EndReason::ClientIo(e.to_string());
        }
        if first.disconnect {
            break 'relay EndReason::GuacdClosed;
        }

        tokio::pin!(stop);
        let mut buf = vec![0u8; 16 * 1024];
        let client_deadline = tokio::time::sleep(cfg.client_idle);
        let guacd_deadline = tokio::time::sleep(cfg.guacd_idle);
        tokio::pin!(client_deadline, guacd_deadline);
        loop {
            tokio::select! {
                _ = &mut stop => break 'relay EndReason::Stopped,
                _ = &mut client_deadline => break 'relay EndReason::ClientIdle,
                _ = &mut guacd_deadline => break 'relay EndReason::GuacdIdle,
                read = guacd.read(&mut buf) => {
                    let n = match read {
                        Ok(0) => break 'relay EndReason::GuacdClosed,
                        Ok(n) => n,
                        Err(e) => break 'relay EndReason::GuacdIo(e.to_string()),
                    };
                    guacd_deadline.as_mut().reset(tokio::time::Instant::now() + cfg.guacd_idle);
                    from_guacd.push(&buf[..n]);
                    loop {
                        let mut frame = String::new();
                        let d = match drain(&mut from_guacd, &mut frame, unit, cfg.frame_bytes) {
                            Ok(d) => d,
                            Err(e) => break 'relay EndReason::GuacdProtocol(e),
                        };
                        if !frame.is_empty() {
                            to_client_bytes += frame.len() as u64;
                            if let Err(e) = tx.send(ServerFrame::Text(frame)).await {
                                break 'relay EndReason::ClientIo(e.to_string());
                            }
                        }
                        if d.disconnect {
                            break 'relay EndReason::GuacdClosed;
                        }
                        if !d.more {
                            break;
                        }
                    }
                }
                frame = rx.next() => {
                    client_deadline.as_mut().reset(tokio::time::Instant::now() + cfg.client_idle);
                    let text = match frame {
                        None | Some(ClientFrame::Close) => break 'relay EndReason::ClientClosed,
                        Some(ClientFrame::Binary) => {
                            break 'relay EndReason::ClientProtocol("binary WebSocket message".into())
                        }
                        Some(ClientFrame::Other) => continue,
                        Some(ClientFrame::Text(t)) => t,
                    };
                    from_client.push(text.as_bytes());
                    let mut to_guacd = String::new();
                    let mut pongs = String::new();
                    let mut disconnect = false;
                    while !disconnect {
                        match from_client.next_instruction() {
                            Ok(None) => break,
                            Ok(Some(i)) if i.is_internal() => {
                                if i.args.len() >= 2 && i.args[0] == "ping" {
                                    Instruction::new("", ["ping", i.args[1].as_str()])
                                        .encode_into(&mut pongs, unit);
                                }
                            }
                            Ok(Some(i)) => {
                                disconnect = i.opcode == "disconnect";
                                i.encode_into(&mut to_guacd, LengthUnit::CodePoints);
                            }
                            Err(e) => break 'relay EndReason::ClientProtocol(e.to_string()),
                        }
                    }
                    if !pongs.is_empty() {
                        to_client_bytes += pongs.len() as u64;
                        if let Err(e) = tx.send(ServerFrame::Text(pongs)).await {
                            break 'relay EndReason::ClientIo(e.to_string());
                        }
                    }
                    if !to_guacd.is_empty() {
                        to_guacd_bytes += to_guacd.len() as u64;
                        if let Err(e) = guacd.write_all(to_guacd.as_bytes()).await {
                            break 'relay EndReason::GuacdIo(e.to_string());
                        }
                    }
                    if disconnect {
                        break 'relay EndReason::ClientDisconnected;
                    }
                }
            }
        }
    };

    // Let guacd end the remote session now rather than when it notices the socket is gone.
    if !matches!(
        end,
        EndReason::GuacdClosed | EndReason::GuacdIo(_) | EndReason::ClientDisconnected
    ) {
        let bye = Instruction::new("disconnect", Vec::<String>::new()).to_string();
        let _ = tokio::time::timeout(Duration::from_secs(1), guacd.write_all(bye.as_bytes())).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), guacd.shutdown()).await;
    if !matches!(end, EndReason::ClientClosed | EndReason::ClientIo(_)) {
        let _ = tx.send(ServerFrame::close(end.status())).await;
    }
    let _ = tx.close().await;

    RelayStats {
        end,
        duration: started.elapsed(),
        to_client_bytes,
        to_guacd_bytes,
    }
}

struct Drained {
    /// Stopped at the size limit; more complete instructions may be waiting.
    more: bool,
    /// guacd said `disconnect` (included in the output; anything after it is dropped).
    disconnect: bool,
}

/// Move complete instructions from `p` into `out` (re-encoded for the browser) until `out`
/// reaches `limit` bytes or guacd says `disconnect`.
fn drain(
    p: &mut Parser,
    out: &mut String,
    unit: LengthUnit,
    limit: usize,
) -> Result<Drained, String> {
    while out.len() < limit {
        match p.next_instruction() {
            Ok(Some(i)) => {
                i.encode_into(out, unit);
                if i.opcode == "disconnect" {
                    return Ok(Drained {
                        more: false,
                        disconnect: true,
                    });
                }
            }
            Ok(None) => {
                return Ok(Drained {
                    more: false,
                    disconnect: false,
                });
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(Drained {
        more: true,
        disconnect: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handshake::tests::fake_guacd;
    use crate::handshake::{ClientInfo, ConnectionConfig, handshake};
    use crate::protocol::parse_all;
    use futures_channel::mpsc;
    use tokio::io::{DuplexStream, duplex};

    const ARGS: &str = "4.args,13.VERSION_1_5_0,8.hostname,4.port;";

    struct Harness {
        to_relay: mpsc::UnboundedSender<ClientFrame>,
        from_relay: mpsc::UnboundedReceiver<ServerFrame>,
        relay: tokio::task::JoinHandle<RelayStats>,
    }

    /// Handshake against the scripted guacd, then start a relay. Returns the harness and
    /// guacd's end of the connection (after the handshake).
    async fn start(cfg: RelayConfig) -> (Harness, DuplexStream) {
        let (client, mut server) = duplex(1 << 16);
        let guacd = tokio::spawn(async move {
            fake_guacd(&mut server, ARGS).await;
            server
        });
        let conn = ConnectionConfig::new("vnc")
            .set("hostname", "h")
            .set("port", "1");
        let sess = handshake(client, &conn, &ClientInfo::default())
            .await
            .unwrap();
        let server = guacd.await.unwrap();
        let (to_relay, rx) = mpsc::unbounded();
        let (tx, from_relay) = mpsc::unbounded();
        let relay =
            tokio::spawn(
                async move { relay(sess, rx, tx, &cfg, std::future::pending::<()>()).await },
            );
        (
            Harness {
                to_relay,
                from_relay,
                relay,
            },
            server,
        )
    }

    async fn recv_text(h: &mut Harness) -> String {
        match tokio::time::timeout(Duration::from_secs(5), h.from_relay.next())
            .await
            .expect("relay sent nothing")
        {
            Some(ServerFrame::Text(t)) => t,
            other => panic!("expected text, got {other:?}"),
        }
    }

    /// Skip the opening frames (UUID, ready, the scripted size + sync).
    async fn opened(h: &mut Harness) {
        loop {
            let t = recv_text(h).await;
            if parse_all(&t, LengthUnit::Utf16)
                .unwrap()
                .iter()
                .any(|i| i.opcode == "sync")
            {
                return;
            }
        }
    }

    #[tokio::test]
    async fn uuid_first_then_ready_and_display() {
        let id = Uuid::new_v4();
        let (mut h, _guacd) = start(RelayConfig {
            tunnel_id: id,
            ..RelayConfig::default()
        })
        .await;
        let first = recv_text(&mut h).await;
        assert!(first.starts_with(&format!("0.,36.{id};")), "{first}");
        // Then guacd's `ready` and the display updates guacd sent right after it, in
        // whole instructions (each frame parses on its own).
        let mut instrs = parse_all(&first, LengthUnit::Utf16).unwrap();
        while instrs.len() < 4 {
            instrs.extend(parse_all(&recv_text(&mut h).await, LengthUnit::Utf16).unwrap());
        }
        assert_eq!(instrs[0], Instruction::new("", [id.to_string()]));
        let ops: Vec<_> = instrs.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["", "ready", "size", "sync"]);
        drop(h.to_relay);
        let stats = h.relay.await.unwrap();
        assert_eq!(stats.end, EndReason::ClientClosed);
    }

    #[tokio::test]
    async fn pings_are_echoed_not_forwarded_and_lengths_are_converted() {
        let (mut h, mut guacd) = start(RelayConfig::default()).await;
        opened(&mut h).await;
        // Browser → relay: a ping and a clipboard blob with an emoji, UTF-16 lengths.
        h.to_relay
            .unbounded_send(ClientFrame::Text("0.,4.ping,13.1700000000000;".into()))
            .unwrap();
        h.to_relay
            .unbounded_send(ClientFrame::Text("4.blob,1.1,2.😀;3.nop;".into()))
            .unwrap();
        assert_eq!(recv_text(&mut h).await, "0.,4.ping,13.1700000000000;");
        let mut p = Parser::new(LengthUnit::CodePoints);
        let got = crate::handshake::tests::expect_n(&mut guacd, &mut p, 2).await;
        assert_eq!(got[0], Instruction::new("blob", ["1", "😀"]));
        assert_eq!(got[1].opcode, "nop");
        // guacd → browser: code-point lengths in, UTF-16 lengths out, split across writes.
        guacd.write_all("9.clipboard,1".as_bytes()).await.unwrap();
        guacd.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        guacd.write_all(".😀;".as_bytes()).await.unwrap();
        assert_eq!(recv_text(&mut h).await, "9.clipboard,2.😀;");
        // guacd hangs up → the browser gets a normal close ("0").
        drop(guacd);
        let mut closed = None;
        while let Some(f) = h.from_relay.next().await {
            closed = Some(f);
        }
        assert_eq!(
            closed,
            Some(ServerFrame::Close {
                code: 1000,
                reason: "0".into()
            })
        );
        let stats = h.relay.await.unwrap();
        assert_eq!(stats.end, EndReason::GuacdClosed);
        assert!(stats.to_guacd_bytes > 0 && stats.to_client_bytes > 0);
    }

    #[tokio::test]
    async fn client_disconnect_and_idle() {
        let (mut h, mut guacd) = start(RelayConfig::default()).await;
        opened(&mut h).await;
        h.to_relay
            .unbounded_send(ClientFrame::Text("10.disconnect;".into()))
            .unwrap();
        let mut p = Parser::new(LengthUnit::CodePoints);
        let got = crate::handshake::tests::expect_n(&mut guacd, &mut p, 1).await;
        assert_eq!(got[0].opcode, "disconnect");
        // Ends without waiting for guacd to hang up (real guacd doesn't, see `relay`).
        let stats = tokio::time::timeout(Duration::from_secs(2), h.relay)
            .await
            .expect("relay ended")
            .unwrap();
        assert_eq!(stats.end, EndReason::ClientDisconnected);
        let mut rest = vec![];
        guacd.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "guacd sees EOF after the disconnect");

        // A browser that goes quiet is closed with CLIENT_TIMEOUT, and guacd is told.
        let (mut h, mut guacd) = start(RelayConfig {
            client_idle: Duration::from_millis(200),
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;
        let mut p = Parser::new(LengthUnit::CodePoints);
        let got = crate::handshake::tests::expect_n(&mut guacd, &mut p, 1).await;
        assert_eq!(got[0].opcode, "disconnect");
        let last = h.from_relay.collect::<Vec<_>>().await;
        assert_eq!(
            last.last(),
            Some(&ServerFrame::close(Status::ClientTimeout))
        );
        assert_eq!(h.relay.await.unwrap().end, EndReason::ClientIdle);
    }

    #[tokio::test]
    async fn guacd_disconnect_ends_the_tunnel_without_eof() {
        let (mut h, mut guacd) = start(RelayConfig::default()).await;
        opened(&mut h).await;
        guacd
            .write_all(b"5.error,14.Server crashed,3.519;10.disconnect;4.sync,1.9;")
            .await
            .unwrap();
        // guacd keeps the socket open; the relay must not wait for EOF.
        let frames = tokio::time::timeout(Duration::from_secs(2), h.from_relay.collect::<Vec<_>>())
            .await
            .expect("relay ended");
        assert_eq!(
            frames,
            [
                ServerFrame::Text("5.error,14.Server crashed,3.519;10.disconnect;".into()),
                ServerFrame::close(Status::Success),
            ]
        );
        assert_eq!(h.relay.await.unwrap().end, EndReason::GuacdClosed);
        drop(guacd);
    }

    #[tokio::test]
    async fn garbage_from_browser_closes_with_bad_request() {
        let (mut h, _guacd) = start(RelayConfig::default()).await;
        opened(&mut h).await;
        h.to_relay
            .unbounded_send(ClientFrame::Text("hello".into()))
            .unwrap();
        let last = h.from_relay.collect::<Vec<_>>().await;
        assert_eq!(
            last.last(),
            Some(&ServerFrame::close(Status::ClientBadRequest))
        );
        assert!(matches!(
            h.relay.await.unwrap().end,
            EndReason::ClientProtocol(_)
        ));
    }

    #[tokio::test]
    async fn reject_sends_error_then_close() {
        let (mut tx, rx) = mpsc::unbounded();
        reject(&mut tx, Status::ClientUnauthorized, "Console link expired").await;
        let frames = rx.collect::<Vec<_>>().await;
        assert_eq!(
            frames,
            [
                ServerFrame::Text("5.error,20.Console link expired,3.769;".into()),
                ServerFrame::Close {
                    code: 1008,
                    reason: "769".into()
                }
            ]
        );
    }
}
