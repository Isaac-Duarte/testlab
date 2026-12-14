//! Guacamole protocol client for the guacd side of Testlab's browser consoles.
//!
//! The browser runs guacamole-common-js; labd upgrades its request to a WebSocket and uses
//! this crate to:
//!
//! 1. turn a lab-core [`ConsoleEndpoint`](lab_core::ConsoleEndpoint) into a guacd protocol
//!    and parameters ([`connection_config`]),
//! 2. connect to guacd and run the handshake ([`connect`]),
//! 3. relay instructions between the WebSocket and guacd ([`relay()`]).
//!
//! guacd (the official `guacamole/guacd` image) does the actual VNC/RDP/SSH work. Its 1.6.0
//! build has no SPICE plugin, so SPICE endpoints are rejected up front with a hint.

pub mod error;
pub mod handshake;
pub mod headless;
pub mod params;
pub mod protocol;
pub mod recording;
pub mod relay;
pub mod status;

pub use error::{GuacError, GuacResult};
pub use handshake::{
    ClientInfo, ConnectionConfig, GuacdSession, ProtocolVersion, connect, handshake,
};
pub use headless::{
    HeadlessEndReason, HeadlessRecordingConfig, HeadlessRecordingStats, record_headless,
    record_headless_session,
};
pub use params::{
    SPICE_HINT, connection_config, connection_config_with_options, join_config, supported,
};
pub use protocol::{Instruction, LengthUnit, ParseError, Parser};
pub use recording::{
    DEFAULT_MAX_RECORDING_BYTES, GuacRecorder, RecordingControl, RecordingOutcome,
    RecordingPauseGuard, RecordingTarget, should_record_instruction,
};
pub use relay::{
    ClientFrame, EndReason, RelayConfig, RelayStats, SUBPROTOCOL, ServerFrame, reject, relay,
};
pub use status::Status;

/// Timeout applied to best-effort disconnect/close teardown I/O.
pub(crate) const TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Write all `bytes` to `stream` and flush so `guacd` sees the instruction promptly.
pub(crate) async fn write_and_flush<S: tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    bytes: &[u8],
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    stream.write_all(bytes).await?;
    stream.flush().await
}

/// Best-effort bounded `disconnect` instruction + graceful TCP shutdown toward `guacd`.
pub(crate) async fn disconnect_guacd<S: tokio::io::AsyncWrite + Unpin>(guacd: &mut S) {
    use tokio::io::AsyncWriteExt as _;
    let bye = Instruction::new("disconnect", Vec::<String>::new()).to_string();
    let _ = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
        let _ = write_and_flush(guacd, bye.as_bytes()).await;
        let _ = guacd.shutdown().await;
    })
    .await;
}

/// Tear down a `guacd` stream cleanly: send `disconnect` unless writes were already dirty or the
/// remote side already closed, otherwise perform a bounded TCP shutdown.
pub(crate) async fn teardown_guacd<S: tokio::io::AsyncWrite + Unpin>(
    guacd: &mut S,
    write_dirty: bool,
    already_closed: bool,
) {
    use tokio::io::AsyncWriteExt as _;
    if !write_dirty && !already_closed {
        disconnect_guacd(guacd).await;
    } else {
        let _ = tokio::time::timeout(TEARDOWN_TIMEOUT, guacd.shutdown()).await;
    }
}

/// Failure modes for bounded writes to `guacd`.
pub(crate) enum GuacdWriteError {
    Stopped,
    Idle,
    Io(String),
}

/// Write `bytes` to `guacd` under `timeout` while racing against `stop`.
pub(crate) async fn write_guacd_bounded<S, Stop>(
    guacd: &mut S,
    bytes: &[u8],
    timeout: std::time::Duration,
    stop: &mut std::pin::Pin<&mut Stop>,
) -> Result<(), GuacdWriteError>
where
    S: tokio::io::AsyncWrite + Unpin,
    Stop: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = &mut *stop => Err(GuacdWriteError::Stopped),
        res = tokio::time::timeout(timeout, write_and_flush(guacd, bytes)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(GuacdWriteError::Io(e.to_string())),
            Err(_) => Err(GuacdWriteError::Idle),
        },
    }
}

/// Failure modes for a `guacd.read(...)` result fed into a [`Parser`].
pub(crate) enum GuacdReadError {
    Closed,
    Protocol(String),
    Io(String),
}

/// Handle a `guacd.read` result: detect clean EOF vs mid-instruction EOF, reset `deadline`, and
/// push received bytes into `parser`.
pub(crate) fn ingest_guacd_read(
    read: std::io::Result<usize>,
    buf: &[u8],
    parser: &mut Parser,
    deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    idle: std::time::Duration,
) -> Result<(), GuacdReadError> {
    let n = match read {
        Ok(0) if parser.buffered() > 0 => {
            return Err(GuacdReadError::Protocol(
                "guacd closed mid-instruction".into(),
            ));
        }
        Ok(0) => return Err(GuacdReadError::Closed),
        Ok(n) => n,
        Err(e) => return Err(GuacdReadError::Io(e.to_string())),
    };
    deadline.reset(tokio::time::Instant::now() + idle);
    parser.push(&buf[..n]);
    Ok(())
}

/// Poll an optional pinned [`tokio::time::Sleep`], pending forever when `None`.
pub(crate) async fn wait_optional_sleep(sleep: std::pin::Pin<&mut Option<tokio::time::Sleep>>) {
    match sleep.as_pin_mut() {
        Some(s) => s.await,
        None => std::future::pending().await,
    }
}
