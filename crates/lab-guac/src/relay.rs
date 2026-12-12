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
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

use crate::handshake::GuacdSession;
use crate::protocol::{DEFAULT_MAX_INSTRUCTION, Instruction, LengthUnit, Parser};
use crate::recording::{GuacRecorder, RecordingControl, RecordingOutcome, RecordingTarget};
use crate::status::Status;

/// Maximum unparsed bytes allowed in the client-to-guacd parser buffer (4× max instruction).
const MAX_CLIENT_BUFFERED_BYTES: usize = 4 * DEFAULT_MAX_INSTRUCTION;

/// Maximum length of an echoed internal tunnel `ping` timestamp payload.
const MAX_PING_PAYLOAD_BYTES: usize = 64;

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
    /// Close if the user sends no genuine input (`key`, `mouse`, `touch`, `clipboard`,
    /// `size`, `argv`, `file`, `pipe`, `blob`) for this long. Keepalives (`nop`, `sync`,
    /// `ack`, internal pings) do not reset this timer. `None` (or zero) disables it.
    pub inactivity_timeout: Option<Duration>,
    /// How the browser counts element lengths ([`LengthUnit::Utf16`] for
    /// guacamole-common-js 1.5).
    pub client_lengths: LengthUnit,
    /// Batch guacd's instructions into text frames of about this many bytes.
    pub frame_bytes: usize,
    /// Defense-in-depth read-only mode: only non-input client instructions (`sync`, `nop`,
    /// `ack`, `disconnect`) are forwarded to `guacd`.
    pub read_only: bool,
    /// Optional bounded `.guac` file recording target for server-to-client instructions.
    pub recording: Option<RecordingTarget>,
    /// Optional shared pause/elapsed-time handle wired into [`GuacRecorder`] when
    /// [`Self::recording`] is set. When `None`, a fresh unpaused [`RecordingControl`] is used.
    pub recording_control: Option<RecordingControl>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            tunnel_id: Uuid::new_v4(),
            client_idle: Duration::from_secs(30),
            guacd_idle: Duration::from_secs(30),
            inactivity_timeout: None,
            client_lengths: LengthUnit::Utf16,
            frame_bytes: 8192,
            read_only: false,
            recording: None,
            recording_control: None,
        }
    }
}

impl RelayConfig {
    /// Attach a shared [`RecordingControl`] (pause flag + monotonic `elapsed_ms`) to this
    /// relay configuration.
    #[must_use]
    pub fn with_recording_control(mut self, control: RecordingControl) -> Self {
        self.recording_control = Some(control);
        self
    }
}

/// Client-to-guacd opcodes permitted while [`RelayConfig::read_only`] is true.
fn is_read_only_allowed_client_op(opcode: &str) -> bool {
    matches!(opcode, "sync" | "nop" | "ack" | "disconnect")
}

/// Whether a browser-to-guacd instruction is genuine user activity that should reset
/// [`RelayConfig::inactivity_timeout`]. Protocol keepalives (`nop`, `sync`, `ack`) and
/// internal tunnel pings do not count as user activity.
fn is_user_activity(opcode: &str) -> bool {
    matches!(
        opcode,
        "key" | "mouse" | "touch" | "clipboard" | "size" | "argv" | "file" | "pipe" | "blob"
    )
}

/// Human-readable reason sent in the Guacamole `error` instruction on inactivity disconnect.
fn idle_timeout_message(timeout: Option<Duration>) -> String {
    match timeout.map(|d| d.as_secs()).filter(|&s| s > 0) {
        Some(secs) if secs >= 3600 && secs % 3600 == 0 => {
            let h = secs / 3600;
            let unit = if h == 1 { "hour" } else { "hours" };
            format!("Disconnected after {h} {unit} of inactivity.")
        }
        Some(secs) if secs >= 60 && secs % 60 == 0 => {
            let m = secs / 60;
            let unit = if m == 1 { "minute" } else { "minutes" };
            format!("Disconnected after {m} {unit} of inactivity.")
        }
        Some(secs) => {
            let unit = if secs == 1 { "second" } else { "seconds" };
            format!("Disconnected after {secs} {unit} of inactivity.")
        }
        None => "Disconnected due to inactivity.".into(),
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
    /// No genuine user input arrived before [`RelayConfig::inactivity_timeout`] elapsed.
    IdleTimeout,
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
            Self::IdleTimeout => "idle_timeout",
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
            Self::IdleTimeout => Status::SessionTimeout,
            Self::Stopped | Self::ClientIo(_) => Status::ServerError,
            Self::ClientProtocol(_) => Status::ClientBadRequest,
            Self::GuacdProtocol(_) | Self::GuacdIo(_) => Status::UpstreamError,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RelayStats {
    pub end: EndReason,
    pub duration: Duration,
    pub to_client_bytes: u64,
    pub to_guacd_bytes: u64,
    /// Present when [`RelayConfig::recording`] was configured.
    pub recording: Option<RecordingOutcome>,
}

/// Tell a browser that's already upgraded why there will be no console: an `error`
/// instruction (shown by `Guacamole.Client.onerror`), then a close frame.
pub async fn reject<Tx>(tx: &mut Tx, status: Status, message: &str)
where
    Tx: Sink<ServerFrame> + Unpin,
{
    let err = Instruction::new("error", [message.to_owned(), status.code().to_string()]);
    let _ = tokio::time::timeout(crate::TEARDOWN_TIMEOUT, async {
        let _ = tx
            .send(ServerFrame::Text(err.encode(LengthUnit::Utf16)))
            .await;
        let _ = tx.send(ServerFrame::close(status)).await;
        let _ = tx.close().await;
    })
    .await;
}

async fn send_to_client<Tx, Stop>(
    tx: &mut Tx,
    frame: ServerFrame,
    timeout: Duration,
    stop: &mut Pin<&mut Stop>,
) -> Result<(), EndReason>
where
    Tx: Sink<ServerFrame> + Unpin,
    Tx::Error: std::fmt::Display,
    Stop: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = &mut *stop => Err(EndReason::Stopped),
        res = tokio::time::timeout(timeout, tx.send(frame)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(EndReason::ClientIo(e.to_string())),
            Err(_) => Err(EndReason::ClientIdle),
        },
    }
}

async fn write_to_guacd<S, Stop>(
    guacd: &mut S,
    bytes: &[u8],
    timeout: Duration,
    stop: &mut Pin<&mut Stop>,
) -> Result<(), EndReason>
where
    S: AsyncWrite + Unpin,
    Stop: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = &mut *stop => Err(EndReason::Stopped),
        res = tokio::time::timeout(timeout, crate::write_and_flush(guacd, bytes)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(EndReason::GuacdIo(e.to_string())),
            Err(_) => Err(EndReason::GuacdIdle),
        },
    }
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
    let frame_bytes = cfg.frame_bytes.max(1);
    let (mut to_client_bytes, mut to_guacd_bytes) = (0u64, 0u64);
    let mut guacd_write_dirty = false;

    let mut recorder_create_err: Option<String> = None;
    let mut recorder = match &cfg.recording {
        Some(target) => {
            let control = cfg.recording_control.clone().unwrap_or_default();
            match GuacRecorder::create_with_control(&target.path, target.max_bytes, control) {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!(
                        path = %target.path.display(),
                        error = %e,
                        "console recording could not be opened; continuing without recording"
                    );
                    recorder_create_err = Some(e.to_string());
                    None
                }
            }
        }
        None => None,
    };

    // Tunnel UUID first, then guacd's `ready` (ignored by Guacamole.Client, but handy for
    // anyone debugging the tunnel), then whatever guacd sent right after `ready`.
    let mut out = Instruction::new("", [cfg.tunnel_id.to_string()]).encode(unit);
    Instruction::new("ready", [connection_id]).encode_into(&mut out, unit);
    let first = drain(
        &mut from_guacd,
        &mut out,
        unit,
        usize::MAX,
        recorder.as_mut(),
    );

    // A `disconnect` from either side ends the session right away: guacd keeps the TCP
    // connection open after its side has ended until the client writes or hangs up (its
    // parent process relays each user over a socketpair), so EOF can't be relied on.
    tokio::pin!(stop);
    let end = 'relay: {
        let first = match first {
            Ok(d) => d,
            Err(e) => break 'relay EndReason::GuacdProtocol(e),
        };
        let out_len = out.len() as u64;
        if let Err(reason) =
            send_to_client(&mut tx, ServerFrame::Text(out), cfg.client_idle, &mut stop).await
        {
            break 'relay reason;
        }
        to_client_bytes += out_len;
        if first.disconnect {
            break 'relay EndReason::GuacdClosed;
        }

        let mut buf = vec![0u8; 16 * 1024];
        let client_deadline = tokio::time::sleep(cfg.client_idle);
        let guacd_deadline = tokio::time::sleep(cfg.guacd_idle);
        let inactivity_timeout = cfg.inactivity_timeout.filter(|d| !d.is_zero());
        let inactivity_deadline = inactivity_timeout.map(tokio::time::sleep);
        tokio::pin!(client_deadline, guacd_deadline, inactivity_deadline);
        loop {
            tokio::select! {
                () = &mut stop => break 'relay EndReason::Stopped,
                () = &mut client_deadline => break 'relay EndReason::ClientIdle,
                () = &mut guacd_deadline => break 'relay EndReason::GuacdIdle,
                () = crate::wait_optional_sleep(inactivity_deadline.as_mut()) => {
                    break 'relay EndReason::IdleTimeout
                }
                read = guacd.read(&mut buf) => {
                    let n = match read {
                        Ok(0) => {
                            if from_guacd.buffered() > 0 {
                                break 'relay EndReason::GuacdProtocol(
                                    "guacd closed mid-instruction".into(),
                                );
                            }
                            break 'relay EndReason::GuacdClosed;
                        }
                        Ok(n) => n,
                        Err(e) => break 'relay EndReason::GuacdIo(e.to_string()),
                    };
                    guacd_deadline.as_mut().reset(tokio::time::Instant::now() + cfg.guacd_idle);
                    from_guacd.push(&buf[..n]);
                    loop {
                        let mut frame = String::new();
                        let d = match drain(
                            &mut from_guacd,
                            &mut frame,
                            unit,
                            frame_bytes,
                            recorder.as_mut(),
                        ) {
                            Ok(d) => d,
                            Err(e) => break 'relay EndReason::GuacdProtocol(e),
                        };
                        if !frame.is_empty() {
                            let frame_len = frame.len() as u64;
                            if let Err(reason) = send_to_client(
                                &mut tx,
                                ServerFrame::Text(frame),
                                cfg.client_idle,
                                &mut stop,
                            )
                            .await
                            {
                                break 'relay reason;
                            }
                            to_client_bytes += frame_len;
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
                    if let Err(e) = from_client.try_push(text.as_bytes(), MAX_CLIENT_BUFFERED_BYTES)
                    {
                        break 'relay EndReason::ClientProtocol(e.to_string());
                    }
                    let mut to_guacd = String::new();
                    let mut pongs = String::new();
                    let mut disconnect = false;
                    let mut user_active = false;
                    while !disconnect {
                        match from_client.next_instruction() {
                            Ok(None) => break,
                            Ok(Some(i)) if i.is_internal() => {
                                if let [op, ts, ..] = i.args.as_slice()
                                    && op == "ping"
                                    && ts.len() <= MAX_PING_PAYLOAD_BYTES
                                {
                                    Instruction::new("", ["ping", ts.as_str()])
                                        .encode_into(&mut pongs, unit);
                                    if pongs.len() >= frame_bytes {
                                        let pongs_len = pongs.len() as u64;
                                        let batch = std::mem::take(&mut pongs);
                                        if let Err(reason) = send_to_client(
                                            &mut tx,
                                            ServerFrame::Text(batch),
                                            cfg.client_idle,
                                            &mut stop,
                                        )
                                        .await
                                        {
                                            break 'relay reason;
                                        }
                                        to_client_bytes += pongs_len;
                                    }
                                }
                            }
                            Ok(Some(i)) => {
                                if cfg.read_only && !is_read_only_allowed_client_op(&i.opcode) {
                                    continue;
                                }
                                if is_user_activity(&i.opcode) {
                                    user_active = true;
                                }
                                disconnect = i.opcode == "disconnect";
                                i.encode_into(&mut to_guacd, LengthUnit::CodePoints);
                            }
                            Err(e) => break 'relay EndReason::ClientProtocol(e.to_string()),
                        }
                    }
                    if user_active
                        && let (Some(timeout), Some(sleep)) = (
                            inactivity_timeout,
                            inactivity_deadline.as_mut().as_pin_mut(),
                        )
                    {
                        sleep.reset(tokio::time::Instant::now() + timeout);
                    }
                    if !pongs.is_empty() {
                        let pongs_len = pongs.len() as u64;
                        if let Err(reason) = send_to_client(
                            &mut tx,
                            ServerFrame::Text(pongs),
                            cfg.client_idle,
                            &mut stop,
                        )
                        .await
                        {
                            break 'relay reason;
                        }
                        to_client_bytes += pongs_len;
                    }
                    if !to_guacd.is_empty() {
                        let to_guacd_len = to_guacd.len() as u64;
                        if let Err(reason) = write_to_guacd(
                            &mut guacd,
                            to_guacd.as_bytes(),
                            cfg.guacd_idle,
                            &mut stop,
                        )
                        .await
                        {
                            guacd_write_dirty = true;
                            break 'relay reason;
                        }
                        to_guacd_bytes += to_guacd_len;
                    }
                    if disconnect {
                        break 'relay EndReason::ClientDisconnected;
                    }
                }
            }
        }
    };

    // Let guacd end the remote session now rather than when it notices the socket is gone,
    // unless our last write to guacd was interrupted/failed (to avoid injecting `disconnect`
    // mid-instruction on a stalled or partially written TCP stream).
    if !guacd_write_dirty
        && !matches!(
            end,
            EndReason::GuacdClosed | EndReason::GuacdIo(_) | EndReason::ClientDisconnected
        )
    {
        crate::disconnect_guacd(&mut guacd).await;
    } else {
        let _ = tokio::time::timeout(crate::TEARDOWN_TIMEOUT, guacd.shutdown()).await;
    }
    let _ = tokio::time::timeout(crate::TEARDOWN_TIMEOUT, async {
        if matches!(end, EndReason::IdleTimeout) {
            let msg = idle_timeout_message(cfg.inactivity_timeout.filter(|d| !d.is_zero()));
            let err = Instruction::new("error", [msg, Status::SessionTimeout.code().to_string()]);
            let encoded = err.encode(unit);
            let encoded_len = encoded.len() as u64;
            if tx.send(ServerFrame::Text(encoded)).await.is_ok() {
                to_client_bytes += encoded_len;
            }
        }
        if !matches!(end, EndReason::ClientClosed | EndReason::ClientIo(_)) {
            let _ = tx.send(ServerFrame::close(end.status())).await;
        }
        let _ = tx.close().await;
    })
    .await;

    let recording = match recorder {
        Some(r) => Some(r.finish()),
        None => recorder_create_err.map(|io_error| RecordingOutcome {
            bytes_written: 0,
            frames: 0,
            duration_ms: None,
            capped: false,
            io_error: Some(io_error),
        }),
    };

    RelayStats {
        end,
        duration: started.elapsed(),
        to_client_bytes,
        to_guacd_bytes,
        recording,
    }
}

struct Drained {
    /// Stopped at the size limit; more complete instructions may be waiting.
    more: bool,
    /// guacd said `disconnect` (included in the output; anything after it is dropped).
    disconnect: bool,
}

/// Move complete instructions from `p` into `out` (re-encoded for the browser) until `out`
/// reaches `limit` bytes or guacd says `disconnect`. Always drains at least one instruction
/// when available so `limit == 0` cannot livelock. When `recorder` is present, tees each
/// complete server-to-client instruction into the `.guac` recording.
fn drain(
    p: &mut Parser,
    out: &mut String,
    unit: LengthUnit,
    limit: usize,
    mut recorder: Option<&mut GuacRecorder>,
) -> Result<Drained, String> {
    while out.is_empty() || out.len() < limit {
        match p.next_instruction() {
            Ok(Some(i)) => {
                if let Some(rec) = recorder.as_deref_mut() {
                    rec.record(&i);
                }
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

    #[tokio::test]
    async fn inactivity_timeout_ignores_keepalives_and_sends_session_timeout() {
        let (mut h, mut guacd) = start(RelayConfig {
            client_idle: Duration::from_secs(5),
            guacd_idle: Duration::from_secs(5),
            inactivity_timeout: Some(Duration::from_millis(160)),
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;

        // Repeatedly send pings, nop, sync, ack and guacd frames — none are user input, so
        // the inactivity timeout must still fire.
        let sender = h.to_relay.clone();
        let keepalive = tokio::spawn(async move {
            for i in 0..10u32 {
                let _ = sender.unbounded_send(ClientFrame::Text(format!(
                    "0.,4.ping,1.{i};3.nop;4.sync,1.{i};3.ack,1.0,2.OK,1.0;"
                )));
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        });

        let stats = tokio::time::timeout(Duration::from_secs(2), h.relay)
            .await
            .expect("relay timed out")
            .unwrap();
        keepalive.abort();
        assert_eq!(stats.end, EndReason::IdleTimeout);
        assert_eq!(stats.end.as_str(), "idle_timeout");

        // guacd was told to disconnect.
        let mut p = Parser::new(LengthUnit::CodePoints);
        let mut saw_disconnect = false;
        let mut buf = [0u8; 1024];
        loop {
            let n = guacd.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            p.push(&buf[..n]);
            while let Some(i) = p.next_instruction().unwrap() {
                if i.opcode == "disconnect" {
                    saw_disconnect = true;
                }
            }
        }
        assert!(saw_disconnect, "expected disconnect forwarded to guacd");

        // Browser got an `error` instruction with code 522 followed by a SessionTimeout close.
        let frames = h.from_relay.collect::<Vec<_>>().await;
        assert_eq!(
            frames.last(),
            Some(&ServerFrame::Close {
                code: 1000,
                reason: "522".into(),
            })
        );
        let err_frame = frames
            .iter()
            .rev()
            .find_map(|f| match f {
                ServerFrame::Text(t) if t.contains("5.error,") => Some(t.as_str()),
                _ => None,
            })
            .expect("expected Guacamole error instruction before close");
        let parsed = parse_all(err_frame, LengthUnit::Utf16).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].opcode, "error");
        assert!(parsed[0].args[0].contains("inactivity"), "{parsed:?}");
        assert_eq!(parsed[0].args[1], "522");
    }

    #[tokio::test]
    async fn inactivity_timeout_resets_on_user_input() {
        let (mut h, _guacd) = start(RelayConfig {
            client_idle: Duration::from_secs(5),
            guacd_idle: Duration::from_secs(5),
            inactivity_timeout: Some(Duration::from_millis(180)),
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;

        // Genuine user input (key, mouse, size) resets the timer across >300 ms.
        for instr in [
            "3.key,2.97,1.1;",
            "5.mouse,2.10,2.20,1.0;",
            "4.size,3.800,3.600;",
        ] {
            tokio::time::sleep(Duration::from_millis(90)).await;
            assert!(
                !h.relay.is_finished(),
                "relay closed early while receiving user input"
            );
            h.to_relay
                .unbounded_send(ClientFrame::Text(instr.into()))
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !h.relay.is_finished(),
            "relay should still be open right after user input"
        );

        // Once user input stops, it closes with IdleTimeout even if sync/nop continue.
        h.to_relay
            .unbounded_send(ClientFrame::Text("3.nop;4.sync,1.9;".into()))
            .unwrap();
        let stats = tokio::time::timeout(Duration::from_secs(2), h.relay)
            .await
            .expect("relay timed out after input stopped")
            .unwrap();
        assert_eq!(stats.end, EndReason::IdleTimeout);
    }

    #[test]
    fn idle_timeout_message_formats_units() {
        assert_eq!(
            idle_timeout_message(Some(Duration::from_mins(30))),
            "Disconnected after 30 minutes of inactivity."
        );
        assert_eq!(
            idle_timeout_message(Some(Duration::from_mins(1))),
            "Disconnected after 1 minute of inactivity."
        );
        assert_eq!(
            idle_timeout_message(Some(Duration::from_hours(1))),
            "Disconnected after 1 hour of inactivity."
        );
        assert_eq!(
            idle_timeout_message(Some(Duration::from_hours(2))),
            "Disconnected after 2 hours of inactivity."
        );
        assert_eq!(
            idle_timeout_message(Some(Duration::from_secs(45))),
            "Disconnected after 45 seconds of inactivity."
        );
        assert_eq!(
            idle_timeout_message(None),
            "Disconnected due to inactivity."
        );
    }

    #[tokio::test]
    async fn read_only_relay_drops_client_input_instructions() {
        let (mut h, mut guacd) = start(RelayConfig {
            read_only: true,
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;

        // Input instructions are dropped; sync and disconnect still pass through.
        h.to_relay
            .unbounded_send(ClientFrame::Text(
                "3.key,2.97,1.1;5.mouse,2.10,2.20,1.0;4.size,3.800,3.600;9.clipboard,2.hi;4.sync,2.99;10.disconnect;"
                    .into(),
            ))
            .unwrap();

        let mut p = Parser::new(LengthUnit::CodePoints);
        let got = crate::handshake::tests::expect_n(&mut guacd, &mut p, 2).await;
        let ops: Vec<&str> = got.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["sync", "disconnect"]);
        assert_eq!(h.relay.await.unwrap().end, EndReason::ClientDisconnected);
    }

    #[tokio::test]
    async fn relay_tees_valid_guac_recording_and_respects_cap() {
        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("session.guac");
        let (mut h, mut guacd) = start(RelayConfig {
            recording: Some(RecordingTarget::new(&rec_path, 4096)),
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;

        guacd
            .write_all(
                b"4.rect,1.0,1.0,1.0,3.100,3.100;5.cfill,2.14,1.0,2.30,2.40,2.50,3.255;3.nop;4.sync,4.2234,1.0;10.disconnect;",
            )
            .await
            .unwrap();

        let _frames = h.from_relay.collect::<Vec<_>>().await;
        let stats = h.relay.await.unwrap();
        assert_eq!(stats.end, EndReason::GuacdClosed);
        let outcome = stats.recording.expect("recording outcome");
        assert!(!outcome.capped);
        assert_eq!(outcome.io_error, None);
        assert_eq!(outcome.frames, 2);
        assert_eq!(outcome.duration_ms, Some(1000));

        let data = std::fs::read_to_string(&rec_path).unwrap();
        let parsed = parse_all(&data, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        // Initial size + sync from fake_guacd, plus rect + cfill + sync; nop & disconnect excluded.
        assert_eq!(ops, ["size", "sync", "rect", "cfill", "sync"]);
    }

    #[tokio::test]
    async fn relay_pause_blanks_recording_while_keeping_live_browser_stream() {
        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("paused_relay.guac");
        let control = RecordingControl::new();
        let (mut h, mut guacd) = start(
            RelayConfig {
                recording: Some(RecordingTarget::new(&rec_path, 64 * 1024)),
                ..RelayConfig::default()
            }
            .with_recording_control(control.clone()),
        )
        .await;
        opened(&mut h).await;

        // Pause before sending secret canvas update; live browser still receives it,
        // but the .guac file must not contain it.
        control.pause();
        guacd
            .write_all(
                b"3.img,1.4,2.14,1.0,9.image/png,1.0,1.0;4.blob,1.4,12.c2VjcmV0LXB3;3.end,1.4;4.sync,4.2000,1.0;",
            )
            .await
            .unwrap();
        // Wait until the live browser has received the paused frame so we know the relay processed it.
        let mut live_saw_secret_frame = false;
        while !live_saw_secret_frame {
            let text = recv_text(&mut h).await;
            if text.contains("c2VjcmV0LXB3") {
                live_saw_secret_frame = true;
            }
        }

        // Unpause and send a public frame + disconnect.
        control.resume();
        guacd
            .write_all(b"4.rect,1.0,1.0,1.0,2.50,2.50;4.sync,4.3000,1.0;10.disconnect;")
            .await
            .unwrap();

        let _rest = h.from_relay.collect::<Vec<_>>().await;
        let stats = h.relay.await.unwrap();
        assert_eq!(stats.end, EndReason::GuacdClosed);
        let outcome = stats.recording.expect("recording outcome");
        assert_eq!(outcome.frames, 2); // initial sync (1234) + resumed sync (3000)

        let data = std::fs::read_to_string(&rec_path).unwrap();
        assert!(
            !data.contains("c2VjcmV0LXB3"),
            "paused frame leaked to .guac"
        );
        let parsed = parse_all(&data, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "sync", "rect", "sync"]);
    }

    #[tokio::test]
    async fn relay_with_initially_paused_control_suppresses_initial_frames() {
        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("initially_paused.guac");
        let control = RecordingControl::new();
        control.pause();

        let (mut h, mut guacd) = start(
            RelayConfig {
                recording: Some(RecordingTarget::new(&rec_path, 64 * 1024)),
                ..RelayConfig::default()
            }
            .with_recording_control(control.clone()),
        )
        .await;
        opened(&mut h).await;

        // Initial size + sync arrived while paused -> suppressed; now unpause and send a frame.
        control.resume();
        guacd
            .write_all(b"4.rect,1.0,1.0,1.0,2.20,2.20;4.sync,4.5000,1.0;10.disconnect;")
            .await
            .unwrap();

        let _frames = h.from_relay.collect::<Vec<_>>().await;
        let stats = h.relay.await.unwrap();
        assert_eq!(stats.end, EndReason::GuacdClosed);
        assert_eq!(stats.recording.as_ref().unwrap().frames, 1);

        let parsed = parse_all(
            &std::fs::read_to_string(&rec_path).unwrap(),
            LengthUnit::CodePoints,
        )
        .unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["rect", "sync"]);
    }

    #[tokio::test]
    async fn frame_bytes_zero_does_not_livelock() {
        let (mut h, mut guacd) = start(RelayConfig {
            frame_bytes: 0,
            ..RelayConfig::default()
        })
        .await;
        opened(&mut h).await;
        guacd
            .write_all(b"4.rect,1.0,1.0,1.0,2.10,2.10;10.disconnect;")
            .await
            .unwrap();
        let frames = tokio::time::timeout(Duration::from_secs(2), h.from_relay.collect::<Vec<_>>())
            .await
            .expect("relay with frame_bytes == 0 must not livelock");
        let text_joined: String = frames
            .iter()
            .filter_map(|f| match f {
                ServerFrame::Text(t) => Some(t.as_str()),
                ServerFrame::Close { .. } => None,
            })
            .collect();
        assert!(text_joined.contains("4.rect,"));
        assert!(text_joined.contains("10.disconnect;"));
        assert_eq!(h.relay.await.unwrap().end, EndReason::GuacdClosed);
    }

    #[tokio::test]
    async fn oversized_client_frame_rejected_before_buffering() {
        let (mut h, _guacd) = start(RelayConfig::default()).await;
        opened(&mut h).await;
        let huge = "3.nop;".repeat((MAX_CLIENT_BUFFERED_BYTES / 6) + 10);
        h.to_relay.unbounded_send(ClientFrame::Text(huge)).unwrap();
        let frames = tokio::time::timeout(Duration::from_secs(2), h.from_relay.collect::<Vec<_>>())
            .await
            .expect("oversized client frame must close promptly");
        assert_eq!(
            frames.last(),
            Some(&ServerFrame::close(Status::ClientBadRequest))
        );
        assert!(matches!(
            h.relay.await.unwrap().end,
            EndReason::ClientProtocol(_)
        ));
    }

    #[tokio::test]
    async fn reject_times_out_on_stalled_sink() {
        let (mut tx, _stalled_rx) = mpsc::channel::<ServerFrame>(0);
        tokio::time::timeout(
            Duration::from_secs(3),
            reject(&mut tx, Status::ServerError, "backend unavailable"),
        )
        .await
        .expect("reject must complete within teardown timeout on stalled sink");
    }

    #[tokio::test]
    async fn stalled_client_sink_unblocks_and_tears_down_within_timeout() {
        use futures_channel::oneshot;

        let (client, mut server) = duplex(1 << 16);
        let guacd_task = tokio::spawn(async move {
            fake_guacd(&mut server, ARGS).await;
            server
        });
        let conn = ConnectionConfig::new("vnc")
            .set("hostname", "h")
            .set("port", "1");
        let sess = handshake(client, &conn, &ClientInfo::default())
            .await
            .unwrap();
        let _guacd = guacd_task.await.unwrap();

        let (_to_relay, rx) = mpsc::unbounded();
        // Zero-capacity bounded sink with receiver kept alive and never polled -> `tx.send` stalls.
        let (tx, _stalled_rx) = mpsc::channel::<ServerFrame>(0);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let cfg = RelayConfig {
            client_idle: Duration::from_secs(30),
            guacd_idle: Duration::from_secs(30),
            ..RelayConfig::default()
        };
        let relay_handle = tokio::spawn(async move {
            relay(sess, rx, tx, &cfg, async {
                let _ = stop_rx.await;
            })
            .await
        });

        // Give relay a moment to enter the initial/in-loop send on the full channel, then stop it.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let _ = stop_tx.send(());

        let stats = tokio::time::timeout(Duration::from_secs(2), relay_handle)
            .await
            .expect("relay with stalled client sink must finish within teardown timeout")
            .unwrap();
        assert_eq!(stats.end, EndReason::Stopped);
    }
}
