//! Lazy ephemeral loopback TCP bridge (`TcpBridge`) that lets `guacd` on the controller
//! connect to a remote VM's console (VNC, SPICE, RDP, or SSH) over the multiplexed WebSocket
//! tunnel with zero inbound ports on worker nodes.
//!
//! Each call to [`TcpBridge::bind`] allocates a fresh `127.0.0.1:0` TCP listener, spawns a
//! single-use accept task bounded by `accept_timeout`, drops the listener the moment `guacd`
//! connects so no second client can attach, and opens an SSRF-safe [`StreamTarget::Console`]
//! stream over [`NodeSession`].

use std::sync::Arc;
use std::time::Duration;

use lab_core::{ConsoleProtocol, LabError, LabResult};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::session::{NodeSession, StreamEvent};
use lab_node_proto::protocol::{MAX_STREAM_CHUNK_BYTES, StreamTarget};
use tokio_util::sync::CancellationToken;

/// Timeout for the remote worker node to dial its local console socket and reply `StreamReady`.
const CONSOLE_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Ephemeral single-use loopback TCP listener bridging `guacd` to a remote VM console.
pub struct TcpBridge;

impl TcpBridge {
    /// Bind an ephemeral `127.0.0.1` port and spawn a single-accept bridge task.
    ///
    /// Returns the local TCP port to hand to `guacd`. The worker node resolves the authoritative
    /// local graphics port or guest IP/port directly from `(backend_ref, protocol)`.
    pub async fn bind(
        session: Arc<NodeSession>,
        backend_ref: String,
        protocol: ConsoleProtocol,
        accept_timeout: Duration,
    ) -> LabResult<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            LabError::backend(
                format!("Couldn't bind local console bridge port: {e}"),
                Some("Check local ephemeral port availability on the controller host."),
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| {
                LabError::backend(format!("Couldn't read console bridge address: {e}"), None)
            })?
            .port();

        tokio::spawn(async move {
            run_bridge(listener, session, backend_ref, protocol, accept_timeout).await;
        });

        Ok(port)
    }
}

async fn run_bridge(
    listener: TcpListener,
    session: Arc<NodeSession>,
    backend_ref: String,
    protocol: ConsoleProtocol,
    accept_timeout: Duration,
) {
    let accepted = tokio::time::timeout(accept_timeout, listener.accept()).await;
    // Drop listener immediately so only one client (guacd) can ever attach to this port.
    drop(listener);

    let (tcp, _peer) = match accepted {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            tracing::warn!(backend_ref, ?protocol, error = %e, "console bridge accept failed");
            return;
        }
        Err(_) => {
            tracing::debug!(
                backend_ref,
                ?protocol,
                "console bridge timed out waiting for client"
            );
            return;
        }
    };

    if let Err(e) = pump_console(tcp, session, &backend_ref, protocol).await {
        tracing::debug!(backend_ref, ?protocol, error = %e, "console bridge ended");
    }
}

async fn pump_console(
    tcp: TcpStream,
    session: Arc<NodeSession>,
    backend_ref: &str,
    protocol: ConsoleProtocol,
) -> LabResult<()> {
    let _ = tcp.set_nodelay(true);
    let stream = session
        .open_stream(
            StreamTarget::Console {
                backend_ref: backend_ref.to_owned(),
                protocol,
            },
            CONSOLE_STREAM_OPEN_TIMEOUT,
        )
        .await?;

    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let (writer, mut reader) = stream.split();
    let stop = CancellationToken::new();

    // Run TCP->WS and WS->TCP concurrently so backpressure on outbound `send_credits` never
    // starves inbound draining and `StreamCredit` replenishment (preventing >credit_window
    // bidirectional deadlock).
    let tcp_to_ws = async {
        let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];
        loop {
            let read_res = tokio::select! {
                () = stop.cancelled() => return Ok(()),
                res = tcp_read.read(&mut buf) => res,
            };
            match read_res {
                Ok(0) => {
                    // Propagate TCP half-close without aborting the reverse direction.
                    let _ = writer.send_fin().await;
                    return Ok(());
                }
                Ok(n) => {
                    let send_res = tokio::select! {
                        () = stop.cancelled() => return Ok(()),
                        res = writer.send_chunk(&buf[..n]) => res,
                    };
                    if let Err(e) = send_res {
                        stop.cancel();
                        return Err(e);
                    }
                }
                Err(e) => {
                    stop.cancel();
                    return Err(LabError::backend(
                        format!("Console bridge TCP read error: {e}"),
                        None,
                    ));
                }
            }
        }
    };

    let ws_to_tcp = async {
        loop {
            let ev = tokio::select! {
                () = stop.cancelled() => return Ok(()),
                ev = reader.recv() => ev,
            };
            match ev {
                Some(StreamEvent::Data(data)) => {
                    let write_res = tokio::select! {
                        () = stop.cancelled() => return Ok(()),
                        res = tcp_write.write_all(&data) => res,
                    };
                    if let Err(e) = write_res {
                        stop.cancel();
                        return Err(LabError::backend(
                            format!("Console bridge TCP write error: {e}"),
                            None,
                        ));
                    }
                }
                Some(StreamEvent::Fin) => {
                    let _ = tcp_write.shutdown().await;
                    return Ok(());
                }
                Some(StreamEvent::Close { .. }) | None => {
                    let _ = tcp_write.shutdown().await;
                    stop.cancel();
                    return Ok(());
                }
            }
        }
    };

    let (tx_res, rx_res) = tokio::join!(tcp_to_ws, ws_to_tcp);
    writer.close(None).await;
    tx_res?;
    rx_res
}
