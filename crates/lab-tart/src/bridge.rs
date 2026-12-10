//! Ephemeral loopback TCP bridge that lets `guacd` on the Linux host connect to a remote
//! Mac Tart VM's VNC server over the multiplexed WebSocket tunnel with zero inbound ports.
//!
//! Each call to [`VncBridge::bind`] allocates a fresh `127.0.0.1:0` TCP listener, spawns a
//! single-use accept task bounded by `accept_timeout` (default 75s), drops the listener the
//! moment `guacd` connects so no second client can attach, and pumps raw RFB bytes over a
//! [`crate::OpenedStream`] until either side closes.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{LabError, LabResult};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use crate::hub::{NodeHub, StreamEvent};
use crate::protocol::{MAX_STREAM_CHUNK_BYTES, StreamTarget};

/// Timeout for the remote Mac node to dial its local VNC socket and reply with `StreamReady`.
const VNC_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Ephemeral single-use loopback TCP listener bridging `guacd` to a remote Tart VNC server.
pub struct VncBridge;

impl VncBridge {
    /// Bind an ephemeral `127.0.0.1` port and spawn a single-accept bridge task.
    ///
    /// Returns the local TCP port to hand to `guacd` in [`lab_core::ConsoleEndpoint`].
    pub async fn bind(
        hub: Arc<NodeHub>,
        backend_ref: String,
        accept_timeout: Duration,
    ) -> LabResult<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            LabError::backend(
                format!("Couldn't bind local VNC bridge port: {e}"),
                Some("Check local ephemeral port availability on the host."),
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| LabError::backend(format!("Couldn't read VNC bridge address: {e}"), None))?
            .port();

        tokio::spawn(async move {
            run_bridge(listener, hub, backend_ref, accept_timeout).await;
        });

        Ok(port)
    }
}

async fn run_bridge(
    listener: TcpListener,
    hub: Arc<NodeHub>,
    backend_ref: String,
    accept_timeout: Duration,
) {
    let accepted = tokio::time::timeout(accept_timeout, listener.accept()).await;
    // Immediately drop listener so only one guacd connection can ever use this ephemeral port.
    drop(listener);

    let (tcp, _peer) = match accepted {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            tracing::warn!(backend_ref, error = %e, "VNC bridge accept failed");
            return;
        }
        Err(_) => {
            tracing::debug!(backend_ref, "VNC bridge timed out waiting for guacd");
            return;
        }
    };

    if let Err(e) = pump_vnc(tcp, hub, &backend_ref).await {
        tracing::debug!(backend_ref, error = %e, "VNC bridge ended");
    }
}

async fn pump_vnc(tcp: TcpStream, hub: Arc<NodeHub>, backend_ref: &str) -> LabResult<()> {
    let _ = tcp.set_nodelay(true);
    let mut stream = hub
        .open_stream(
            StreamTarget::Vnc {
                backend_ref: backend_ref.to_owned(),
            },
            VNC_STREAM_OPEN_TIMEOUT,
        )
        .await?;

    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];

    loop {
        tokio::select! {
            read_res = tcp_read.read(&mut buf) => {
                match read_res {
                    Ok(0) => {
                        stream.close(None).await;
                        break;
                    }
                    Ok(n) => {
                        if let Err(e) = stream.send_chunk(&buf[..n]).await {
                            stream.close(None).await;
                            return Err(e);
                        }
                    }
                    Err(e) => {
                        stream.close(None).await;
                        return Err(LabError::backend(format!("VNC bridge TCP read error: {e}"), None));
                    }
                }
            }
            ev = stream.recv() => {
                match ev {
                    Some(StreamEvent::Data(data)) => {
                        if let Err(e) = tcp_write.write_all(&data).await {
                            stream.close(None).await;
                            return Err(LabError::backend(format!("VNC bridge TCP write error: {e}"), None));
                        }
                    }
                    Some(StreamEvent::Fin | StreamEvent::Close { .. }) | None => {
                        let _ = tcp_write.shutdown().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}
