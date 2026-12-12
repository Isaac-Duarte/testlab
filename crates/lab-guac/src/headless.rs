//! Headless background `.guac` recorder (no browser WebSocket client required).
//!
//! Connects directly to `guacd` in `read-only` mode using the standard Guacamole handshake,
//! replies to server `sync` instructions (and sends periodic `nop` keepalives when the screen
//! is static) so `guacd` keeps streaming frames, tees all display instructions into a
//! [`GuacRecorder`] honoring pause blanking and `max_bytes`, and disconnects cleanly when the
//! caller's stop signal fires.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{GuacError, GuacResult};
use crate::handshake::{ClientInfo, ConnectionConfig, GuacdSession, connect};
use crate::protocol::{Instruction, LengthUnit, Parser};
use crate::recording::{GuacRecorder, RecordingControl, RecordingOutcome, RecordingTarget};

/// Default timeout for TCP connect + Guacamole handshake with `guacd`.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Default idle timeout if `guacd` stops sending even `nop` keepalives.
const DEFAULT_GUACD_IDLE: Duration = Duration::from_secs(30);

/// Default interval between client `nop` keepalives while no `sync` replies are sent.
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

/// Configuration for [`record_headless`] and [`record_headless_session`].
#[derive(Debug, Clone)]
pub struct HeadlessRecordingConfig {
    /// Destination `.guac` file path and hard byte cap.
    pub target: RecordingTarget,
    /// Shared pause/blanking and monotonic `elapsed_ms` handle.
    pub control: RecordingControl,
    /// Display capabilities advertised to `guacd` during handshake.
    pub client_info: ClientInfo,
    /// Timeout for TCP connect + Guacamole handshake with `guacd`.
    pub connect_timeout: Duration,
    /// Stop with [`HeadlessEndReason::GuacdIdle`] if `guacd` sends nothing for this long.
    pub guacd_idle: Duration,
    /// Periodic `nop` keepalive sent to `guacd` when the screen is idle so `guacd` does not
    /// close the connection for client inactivity. `None` (or zero) disables keepalives.
    pub keepalive_interval: Option<Duration>,
}

impl HeadlessRecordingConfig {
    /// Create a headless recording configuration targeting `target` with sensible defaults.
    pub fn new(target: RecordingTarget) -> Self {
        Self {
            target,
            control: RecordingControl::new(),
            client_info: ClientInfo {
                audio: Vec::new(),
                ..ClientInfo::default()
            },
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            guacd_idle: DEFAULT_GUACD_IDLE,
            keepalive_interval: Some(DEFAULT_KEEPALIVE_INTERVAL),
        }
    }

    /// Use an externally constructed [`RecordingControl`] (pause flag + monotonic `elapsed_ms`).
    #[must_use]
    pub fn with_control(mut self, control: RecordingControl) -> Self {
        self.control = control;
        self
    }

    /// Override the [`ClientInfo`] advertised during the Guacamole handshake.
    #[must_use]
    pub fn with_client_info(mut self, client_info: ClientInfo) -> Self {
        self.client_info = client_info;
        self
    }

    /// Override the TCP connect + handshake timeout.
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Override how long to wait without any bytes from `guacd` before stopping.
    #[must_use]
    pub fn with_guacd_idle(mut self, idle: Duration) -> Self {
        self.guacd_idle = idle;
        self
    }

    /// Override (or disable with `None`) periodic `nop` keepalives sent to `guacd`.
    #[must_use]
    pub fn with_keepalive_interval(mut self, interval: Option<Duration>) -> Self {
        self.keepalive_interval = interval;
        self
    }
}

/// Why a headless recording session stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadlessEndReason {
    /// The caller's `stop` future (or cancellation token) triggered.
    Stopped,
    /// `guacd` ended the session via `disconnect` or EOF.
    GuacdClosed,
    /// `guacd` sent nothing within [`HeadlessRecordingConfig::guacd_idle`].
    GuacdIdle,
    /// The recording file reached [`RecordingTarget::max_bytes`] and stopped cleanly.
    RecordingCapped,
    /// Disk I/O error while writing to the `.guac` file.
    RecordingIo(String),
    /// `guacd` sent invalid Guacamole protocol data.
    GuacdProtocol(String),
    /// Socket I/O error while communicating with `guacd`.
    GuacdIo(String),
}

impl HeadlessEndReason {
    /// Stable `snake_case` label suitable for logs and audit records.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::GuacdClosed => "guacd_closed",
            Self::GuacdIdle => "guacd_idle",
            Self::RecordingCapped => "recording_capped",
            Self::RecordingIo(_) => "recording_io_error",
            Self::GuacdProtocol(_) => "guacd_protocol_error",
            Self::GuacdIo(_) => "guacd_io_error",
        }
    }
}

/// Summary returned once a headless background `.guac` recording finishes.
#[derive(Debug, Clone)]
pub struct HeadlessRecordingStats {
    /// `guacd` connection id (`$<uuid>`) returned in the `ready` instruction.
    pub connection_id: String,
    /// Why the headless recorder stopped.
    pub end: HeadlessEndReason,
    /// Wall-clock duration of the recording loop.
    pub duration: Duration,
    /// Number of `sync` acknowledgements sent back to `guacd`.
    pub syncs_acked: u64,
    /// Final `.guac` file statistics.
    pub recording: RecordingOutcome,
}

/// Connect to `guacd` at `guacd_addr` in `read-only` mode and record frames into a `.guac`
/// file until `stop` resolves, `max_bytes` is reached, or `guacd` disconnects.
///
/// Always forces `read-only=true` on `connection` so headless recording can never inject
/// keyboard or pointer events into the remote desktop.
pub async fn record_headless<Stop>(
    guacd_addr: &str,
    connection: &ConnectionConfig,
    cfg: &HeadlessRecordingConfig,
    stop: Stop,
) -> GuacResult<HeadlessRecordingStats>
where
    Stop: Future<Output = ()>,
{
    let ro_connection = connection.clone().read_only(true);
    let session = connect(
        guacd_addr,
        &ro_connection,
        &cfg.client_info,
        cfg.connect_timeout,
    )
    .await?;
    record_headless_session(session, cfg, stop).await
}

/// Run the headless recorder loop on an already-handshaked [`GuacdSession`].
///
/// Useful when the caller needs `session.connection_id` before starting the recording task,
/// or in tests using in-memory streams.
pub async fn record_headless_session<S, Stop>(
    session: GuacdSession<S>,
    cfg: &HeadlessRecordingConfig,
    stop: Stop,
) -> GuacResult<HeadlessRecordingStats>
where
    S: AsyncRead + AsyncWrite + Unpin,
    Stop: Future<Output = ()>,
{
    let started = Instant::now();
    let GuacdSession {
        stream: mut guacd,
        parser: from_guacd,
        connection_id,
        ..
    } = session;

    let recorder = match GuacRecorder::create_with_control(
        &cfg.target.path,
        cfg.target.max_bytes,
        cfg.control.clone(),
    ) {
        Ok(r) => r,
        Err(e) => {
            crate::disconnect_guacd(&mut guacd).await;
            return Err(GuacError::Io(e));
        }
    };

    Ok(record_headless_with_recorder(
        guacd,
        from_guacd,
        connection_id,
        recorder,
        cfg,
        stop,
        started,
    )
    .await)
}

async fn record_headless_with_recorder<S, Stop>(
    mut guacd: S,
    mut from_guacd: Parser,
    connection_id: String,
    mut recorder: GuacRecorder,
    cfg: &HeadlessRecordingConfig,
    stop: Stop,
    started: Instant,
) -> HeadlessRecordingStats
where
    S: AsyncRead + AsyncWrite + Unpin,
    Stop: Future<Output = ()>,
{
    let mut syncs_acked = 0u64;
    let mut reply_buf = String::with_capacity(64);
    let keepalive_interval = cfg.keepalive_interval.filter(|d| !d.is_zero());
    let mut guacd_write_dirty = false;

    tokio::pin!(stop);
    let mut end = 'record: {
        // Drain any instructions guacd already sent immediately after `ready`.
        let mut pending_syncs = 0u64;
        match drain_headless(
            &mut from_guacd,
            &mut recorder,
            &mut reply_buf,
            &mut pending_syncs,
        ) {
            DrainOutcome::Continue => {}
            DrainOutcome::Stop(reason) => break 'record reason,
        }
        if !reply_buf.is_empty() {
            if let Err(reason) =
                write_guacd_bounded(&mut guacd, reply_buf.as_bytes(), cfg.guacd_idle, &mut stop)
                    .await
            {
                guacd_write_dirty = true;
                break 'record reason;
            }
            syncs_acked += pending_syncs;
            reply_buf.clear();
        }

        let guacd_deadline = tokio::time::sleep(cfg.guacd_idle);
        let keepalive_deadline = keepalive_interval.map(tokio::time::sleep);
        tokio::pin!(guacd_deadline, keepalive_deadline);

        let mut buf = vec![0u8; 16 * 1024];
        loop {
            tokio::select! {
                biased;
                () = &mut stop => break 'record HeadlessEndReason::Stopped,
                () = &mut guacd_deadline => break 'record HeadlessEndReason::GuacdIdle,
                () = crate::wait_optional_sleep(keepalive_deadline.as_mut()) => {
                    let nop = Instruction::new("nop", Vec::<String>::new()).to_string();
                    if let Err(reason) = write_guacd_bounded(
                        &mut guacd,
                        nop.as_bytes(),
                        cfg.guacd_idle,
                        &mut stop,
                    )
                    .await
                    {
                        guacd_write_dirty = true;
                        break 'record reason;
                    }
                    if let (Some(interval), Some(sleep)) = (
                        keepalive_interval,
                        keepalive_deadline.as_mut().as_pin_mut(),
                    ) {
                        sleep.reset(tokio::time::Instant::now() + interval);
                    }
                }
                read = guacd.read(&mut buf) => {
                    let n = match read {
                        Ok(0) => {
                            if from_guacd.buffered() > 0 {
                                break 'record HeadlessEndReason::GuacdProtocol(
                                    "guacd closed mid-instruction".into(),
                                );
                            }
                            break 'record HeadlessEndReason::GuacdClosed;
                        }
                        Ok(n) => n,
                        Err(e) => break 'record HeadlessEndReason::GuacdIo(e.to_string()),
                    };
                    guacd_deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + cfg.guacd_idle);
                    from_guacd.push(&buf[..n]);

                    let mut batch_syncs = 0u64;
                    match drain_headless(
                        &mut from_guacd,
                        &mut recorder,
                        &mut reply_buf,
                        &mut batch_syncs,
                    ) {
                        DrainOutcome::Continue => {}
                        DrainOutcome::Stop(reason) => break 'record reason,
                    }
                    if !reply_buf.is_empty() {
                        if let Err(reason) = write_guacd_bounded(
                            &mut guacd,
                            reply_buf.as_bytes(),
                            cfg.guacd_idle,
                            &mut stop,
                        )
                        .await
                        {
                            guacd_write_dirty = true;
                            break 'record reason;
                        }
                        syncs_acked += batch_syncs;
                        reply_buf.clear();
                        if let (Some(interval), Some(sleep)) = (
                            keepalive_interval,
                            keepalive_deadline.as_mut().as_pin_mut(),
                        ) {
                            sleep.reset(tokio::time::Instant::now() + interval);
                        }
                    }
                }
            }
        }
    };

    if !guacd_write_dirty
        && !matches!(
            end,
            HeadlessEndReason::GuacdClosed | HeadlessEndReason::GuacdIo(_)
        )
    {
        crate::disconnect_guacd(&mut guacd).await;
    } else {
        let _ = tokio::time::timeout(crate::TEARDOWN_TIMEOUT, guacd.shutdown()).await;
    }

    let recording = recorder.finish();
    if !matches!(end, HeadlessEndReason::RecordingIo(_))
        && let Some(err) = &recording.io_error
    {
        if matches!(
            end,
            HeadlessEndReason::Stopped
                | HeadlessEndReason::GuacdClosed
                | HeadlessEndReason::RecordingCapped
        ) {
            end = HeadlessEndReason::RecordingIo(err.clone());
        } else {
            tracing::warn!(
                error = %err,
                end = end.as_str(),
                "headless recording final flush failed"
            );
        }
    }
    HeadlessRecordingStats {
        connection_id,
        end,
        duration: started.elapsed(),
        syncs_acked,
        recording,
    }
}

enum DrainOutcome {
    Continue,
    Stop(HeadlessEndReason),
}

fn drain_headless(
    parser: &mut Parser,
    recorder: &mut GuacRecorder,
    reply_buf: &mut String,
    syncs_acked: &mut u64,
) -> DrainOutcome {
    loop {
        match parser.next_instruction() {
            Ok(Some(instr)) => {
                recorder.record(&instr);
                if instr.opcode == "disconnect" {
                    return DrainOutcome::Stop(HeadlessEndReason::GuacdClosed);
                }
                if recorder.is_capped() {
                    return DrainOutcome::Stop(HeadlessEndReason::RecordingCapped);
                }
                if let Some(err) = recorder.io_error() {
                    return DrainOutcome::Stop(HeadlessEndReason::RecordingIo(err.to_owned()));
                }
                if instr.opcode == "sync"
                    && let Some(ts) = instr.args.first()
                {
                    Instruction::new("sync", [ts.as_str()])
                        .encode_into(reply_buf, LengthUnit::CodePoints);
                    *syncs_acked += 1;
                }
            }
            Ok(None) => return DrainOutcome::Continue,
            Err(e) => return DrainOutcome::Stop(HeadlessEndReason::GuacdProtocol(e.to_string())),
        }
    }
}

async fn write_guacd_bounded<S, Stop>(
    guacd: &mut S,
    bytes: &[u8],
    timeout: Duration,
    stop: &mut Pin<&mut Stop>,
) -> Result<(), HeadlessEndReason>
where
    S: AsyncWrite + Unpin,
    Stop: Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = &mut *stop => Err(HeadlessEndReason::Stopped),
        res = tokio::time::timeout(timeout, crate::write_and_flush(guacd, bytes)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(HeadlessEndReason::GuacdIo(e.to_string())),
            Err(_) => Err(HeadlessEndReason::GuacdIdle),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handshake::read_instruction;
    use crate::protocol::parse_all;
    use futures_channel::oneshot;
    use tokio::net::TcpListener;

    const VNC_ARGS: &str = "4.args,13.VERSION_1_5_0,8.hostname,4.port,9.read-only,8.password;";

    async fn read_next(stream: &mut tokio::net::TcpStream, parser: &mut Parser) -> Instruction {
        tokio::time::timeout(Duration::from_secs(5), read_instruction(stream, parser))
            .await
            .expect("timed out waiting for instruction from headless client")
            .expect("read error")
            .expect("unexpected EOF from headless client")
    }

    async fn complete_mock_handshake(
        stream: &mut tokio::net::TcpStream,
        parser: &mut Parser,
        initial_frames: &[u8],
    ) -> Vec<Instruction> {
        let select = read_next(stream, parser).await;
        assert_eq!(select, Instruction::new("select", ["vnc"]));
        stream.write_all(VNC_ARGS.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut seen = Vec::new();
        loop {
            let instr = read_next(stream, parser).await;
            let done = instr.opcode == "connect";
            seen.push(instr);
            if done {
                break;
            }
        }
        stream
            .write_all(b"5.ready,14.$headless-0001;")
            .await
            .unwrap();
        if !initial_frames.is_empty() {
            stream.write_all(initial_frames).await.unwrap();
        }
        stream.flush().await.unwrap();
        seen
    }

    #[tokio::test]
    async fn headless_tcp_handshake_sync_pause_and_clean_cancel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let control = RecordingControl::new();
        let server_control = control.clone();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut parser = Parser::new(LengthUnit::CodePoints);

            let handshake_instrs = complete_mock_handshake(
                &mut sock,
                &mut parser,
                b"4.size,1.0,4.1280,3.800;4.sync,4.1000,1.0;",
            )
            .await;

            // Verify handshake structure and forced read-only=true.
            let ops: Vec<&str> = handshake_instrs.iter().map(|i| i.opcode.as_str()).collect();
            assert_eq!(ops, ["size", "audio", "video", "image", "connect"]);
            let connect = handshake_instrs.last().unwrap();
            assert_eq!(
                connect.args,
                ["VERSION_1_5_0", "127.0.0.1", "5901", "true", "pw"]
            );

            // Headless recorder must reply to initial `sync,1000`.
            let ack1 = read_next(&mut sock, &mut parser).await;
            assert_eq!(ack1, Instruction::new("sync", ["1000"]));

            // Pause recording and stream a secret frame + sync. Headless recorder must drop
            // the secret frame from `.guac` while still replying to `sync,2000` so guacd
            // stays alive.
            server_control.pause();
            sock.write_all(
                b"3.img,1.1,2.14,1.0,9.image/png,1.0,1.0;4.blob,1.1,16.c2VjcmV0LWZyYW1l;3.end,1.1;4.sync,4.2000,1.0;",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            let ack2 = read_next(&mut sock, &mut parser).await;
            assert_eq!(ack2, Instruction::new("sync", ["2000"]));

            // Resume recording, send a clipboard stream (must be stripped) + public frame + sync.
            server_control.resume();
            sock.write_all(
                b"9.clipboard,1.2,10.text/plain;4.blob,1.2,12.c2VjcmV0LWNw;3.end,1.2;4.rect,1.0,1.0,1.0,2.40,2.40;4.sync,4.3500,1.0;",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            let ack3 = read_next(&mut sock, &mut parser).await;
            assert_eq!(ack3, Instruction::new("sync", ["3500"]));

            // Trigger cancellation and verify clean `disconnect` sent to guacd.
            let _ = stop_tx.send(());
            let bye = read_next(&mut sock, &mut parser).await;
            assert_eq!(bye, Instruction::new("disconnect", Vec::<String>::new()));
        });

        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("headless.guac");
        // Intentionally omit read-only on ConnectionConfig; record_headless must enforce it.
        let conn = ConnectionConfig::new("vnc")
            .set("hostname", "127.0.0.1")
            .set("port", "5901")
            .set("password", "pw");
        let cfg = HeadlessRecordingConfig::new(RecordingTarget::new(&rec_path, 1024 * 1024))
            .with_control(control.clone());

        let stats = record_headless(&addr, &conn, &cfg, async {
            let _ = stop_rx.await;
        })
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(stats.connection_id, "$headless-0001");
        assert_eq!(stats.end, HeadlessEndReason::Stopped);
        assert_eq!(stats.end.as_str(), "stopped");
        assert_eq!(stats.syncs_acked, 3);
        assert!(!stats.recording.capped);
        assert_eq!(stats.recording.io_error, None);
        assert_eq!(stats.recording.frames, 2); // sync 1000 and 3500; 2000 was paused
        assert_eq!(stats.recording.duration_ms, Some(2500));

        let data = std::fs::read_to_string(&rec_path).unwrap();
        assert!(
            !data.contains("c2VjcmV0LWZyYW1l"),
            "paused secret frame leaked"
        );
        assert!(!data.contains("c2VjcmV0LWNw"), "clipboard secret leaked");

        let parsed = parse_all(&data, LengthUnit::CodePoints).unwrap();
        let ops: Vec<&str> = parsed.iter().map(|i| i.opcode.as_str()).collect();
        assert_eq!(ops, ["size", "sync", "rect", "sync"]);
    }

    #[tokio::test]
    async fn headless_enforces_max_recording_bytes_and_disconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let first = Instruction::new("size", ["0", "800", "600"]);
        let second = Instruction::new("sync", ["1000"]);
        let third = Instruction::new("rect", ["0", "0", "0", "800", "600"]);
        let limit = (first.to_string().len() + second.to_string().len() + 2) as u64;

        let initial = format!("{first}{second}{third}");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let _ = complete_mock_handshake(&mut sock, &mut parser, initial.as_bytes()).await;
            // Expect disconnect once cap is reached.
            let mut saw_disconnect = false;
            while let Ok(Some(instr)) = tokio::time::timeout(
                Duration::from_secs(2),
                read_instruction(&mut sock, &mut parser),
            )
            .await
            .unwrap()
            {
                if instr.opcode == "disconnect" {
                    saw_disconnect = true;
                    break;
                }
            }
            assert!(
                saw_disconnect,
                "expected disconnect after hitting max_bytes"
            );
        });

        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("capped.guac");
        let conn = ConnectionConfig::new("vnc")
            .set("hostname", "127.0.0.1")
            .set("port", "5901");
        let cfg = HeadlessRecordingConfig::new(RecordingTarget::new(&rec_path, limit));

        let stats = record_headless(&addr, &conn, &cfg, std::future::pending::<()>())
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(stats.end, HeadlessEndReason::RecordingCapped);
        assert!(stats.recording.capped);
        assert_eq!(stats.recording.frames, 1);

        let data = std::fs::read_to_string(&rec_path).unwrap();
        assert!(data.len() as u64 <= limit);
        let parsed = parse_all(&data, LengthUnit::CodePoints).unwrap();
        assert_eq!(parsed, vec![first, second]);
    }

    #[tokio::test]
    async fn headless_stops_promptly_on_guacd_disconnect_without_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let (hold_tx, hold_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let _ = complete_mock_handshake(
                &mut sock,
                &mut parser,
                b"4.size,1.0,3.640,3.480;4.sync,3.500;10.disconnect;",
            )
            .await;
            // Deliberately keep socket open until client finishes.
            let _ = hold_rx.await;
        });

        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("guacd_close.guac");
        let conn = ConnectionConfig::new("vnc");
        let cfg = HeadlessRecordingConfig::new(RecordingTarget::new(&rec_path, 64 * 1024));

        let stats = tokio::time::timeout(
            Duration::from_secs(2),
            record_headless(&addr, &conn, &cfg, std::future::pending::<()>()),
        )
        .await
        .expect("headless recorder did not stop on guacd disconnect")
        .unwrap();
        let _ = hold_tx.send(());
        server.await.unwrap();

        assert_eq!(stats.end, HeadlessEndReason::GuacdClosed);
        assert_eq!(stats.recording.frames, 1);
    }

    #[tokio::test]
    async fn headless_sends_nop_keepalive_and_honors_guacd_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let _ = complete_mock_handshake(&mut sock, &mut parser, b"").await;

            // Expect at least one `nop` keepalive before `guacd_idle` triggers `disconnect`.
            let first = read_next(&mut sock, &mut parser).await;
            assert_eq!(first, Instruction::new("nop", Vec::<String>::new()));

            let mut saw_disconnect = false;
            while let Ok(Some(instr)) = tokio::time::timeout(
                Duration::from_secs(2),
                read_instruction(&mut sock, &mut parser),
            )
            .await
            .unwrap()
            {
                if instr.opcode == "disconnect" {
                    saw_disconnect = true;
                    break;
                }
            }
            assert!(saw_disconnect, "expected disconnect after guacd_idle");
        });

        let dir = tempfile::tempdir().unwrap();
        let rec_path = dir.path().join("idle.guac");
        let conn = ConnectionConfig::new("vnc");
        let cfg = HeadlessRecordingConfig::new(RecordingTarget::new(&rec_path, 64 * 1024))
            .with_keepalive_interval(Some(Duration::from_millis(40)))
            .with_guacd_idle(Duration::from_millis(180));

        let stats = record_headless(&addr, &conn, &cfg, std::future::pending::<()>())
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(stats.end, HeadlessEndReason::GuacdIdle);
    }

    #[tokio::test]
    async fn headless_surfaces_finish_flush_error_as_recording_io() {
        use std::sync::{Arc, Mutex};
        use tokio::io::duplex;

        let state = Arc::new(Mutex::new(crate::recording::tests::MockSinkState {
            fail_flush: true,
            ..Default::default()
        }));
        let recorder = crate::recording::tests::recorder_with_mock_sink(
            state,
            64 * 1024,
            RecordingControl::new(),
        );
        let (client, mut server) = duplex(4096);
        server
            .write_all(b"4.size,1.0,3.640,3.480;4.sync,3.500;10.disconnect;")
            .await
            .unwrap();
        drop(server);

        let cfg = HeadlessRecordingConfig::new(RecordingTarget::new("mock.guac", 64 * 1024));
        let stats = record_headless_with_recorder(
            client,
            Parser::new(LengthUnit::CodePoints),
            "$flush-err".into(),
            recorder,
            &cfg,
            std::future::pending::<()>(),
            Instant::now(),
        )
        .await;
        assert!(
            matches!(stats.end, HeadlessEndReason::RecordingIo(ref msg) if msg.contains("simulated flush error")),
            "expected RecordingIo, got {:?}",
            stats.end
        );
        assert_eq!(stats.recording.bytes_written, 0);
        assert!(stats.recording.io_error.is_some());
    }
}
