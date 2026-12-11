//! Multiplexed binary stream handlers on the node side: local VNC TCP relay and
//! VirtioFS-staged guest file push/pull transfers.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::node::runner::{TartRunner, create_private_file, ensure_private_dir};
use crate::protocol::{
    MAX_STREAM_CHUNK_BYTES, NodeMessage, RpcError, StreamTarget, WsFrame, encode_stream_frame,
};

#[derive(Clone)]
pub(super) struct NodeOutbound {
    pub(super) control: mpsc::Sender<WsFrame>,
    pub(super) data: mpsc::Sender<WsFrame>,
}

pub(super) enum NodeStreamInbound {
    Data(Vec<u8>),
    Fin,
    Close,
}

pub(super) async fn handle_stream(
    stream_id: u32,
    target: StreamTarget,
    in_rx: mpsc::Receiver<NodeStreamInbound>,
    outbound: NodeOutbound,
    runner: Arc<dyn TartRunner>,
    cancel: CancellationToken,
) {
    match target {
        StreamTarget::Vnc { backend_ref } => {
            handle_vnc_stream(
                stream_id,
                &backend_ref,
                in_rx,
                &outbound,
                runner.as_ref(),
                cancel,
            )
            .await;
        }
        StreamTarget::PushFile {
            backend_ref,
            guest_path,
            ..
        } => {
            handle_push_file_stream(
                stream_id,
                &backend_ref,
                &guest_path,
                in_rx,
                &outbound.control,
                runner.as_ref(),
                cancel,
            )
            .await;
        }
        StreamTarget::PullFile {
            backend_ref,
            guest_path,
            max_bytes,
        } => {
            handle_pull_file_stream(
                stream_id,
                &backend_ref,
                &guest_path,
                max_bytes,
                &outbound,
                runner.as_ref(),
                cancel,
            )
            .await;
        }
    }
}

async fn handle_vnc_stream(
    stream_id: u32,
    backend_ref: &str,
    mut in_rx: mpsc::Receiver<NodeStreamInbound>,
    outbound: &NodeOutbound,
    runner: &dyn TartRunner,
    cancel: CancellationToken,
) {
    let addr = match runner.vnc_endpoint(backend_ref).await {
        Ok(a) => a,
        Err(e) => {
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(e)).await;
            return;
        }
    };

    let tcp = match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = send_stream_close(
                &outbound.control,
                stream_id,
                None,
                Some(RpcError::backend(
                    format!("Couldn't connect to local Tart VNC server: {e}"),
                    None,
                )),
            )
            .await;
            return;
        }
        Err(_) => {
            let _ = send_stream_close(
                &outbound.control,
                stream_id,
                None,
                Some(RpcError::timeout(
                    "Timed out connecting to local VNC server",
                    None,
                )),
            )
            .await;
            return;
        }
    };
    let _ = tcp.set_nodelay(true);

    if send_json(&outbound.control, &NodeMessage::StreamReady { stream_id })
        .await
        .is_err()
    {
        return;
    }

    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];

    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            read_res = tcp_read.read(&mut buf) => {
                match read_res {
                    Ok(0) => {
                        // Send clean EOF on the data lane so it never overtakes trailing VNC frames.
                        let _ = send_stream_close(&outbound.data, stream_id, None, None).await;
                        break;
                    }
                    Ok(n) => {
                        let frame = encode_stream_frame(stream_id, &buf[..n]);
                        if outbound.data.send(WsFrame::Binary(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = send_stream_close(
                            &outbound.control,
                            stream_id,
                            None,
                            Some(RpcError::backend(format!("local VNC read error: {e}"), None)),
                        )
                        .await;
                        break;
                    }
                }
            }
            inbound = in_rx.recv() => {
                match inbound {
                    Some(NodeStreamInbound::Data(bytes)) => {
                        if tcp_write.write_all(&bytes).await.is_err() {
                            let _ = send_stream_close(&outbound.control, stream_id, None, None).await;
                            break;
                        }
                    }
                    Some(NodeStreamInbound::Fin | NodeStreamInbound::Close) | None => {
                        let _ = tcp_write.shutdown().await;
                        break;
                    }
                }
            }
        }
    }
}

async fn handle_push_file_stream(
    stream_id: u32,
    backend_ref: &str,
    guest_path: &str,
    mut in_rx: mpsc::Receiver<NodeStreamInbound>,
    outbound_tx: &mpsc::Sender<WsFrame>,
    runner: &dyn TartRunner,
    cancel: CancellationToken,
) {
    let stage_dir = match runner.checked_staging_dir(backend_ref) {
        Ok(d) => d,
        Err(err) => {
            let _ = send_stream_close(outbound_tx, stream_id, None, Some(err)).await;
            return;
        }
    };
    if let Err(err) = ensure_private_dir(&stage_dir).await {
        let _ = send_stream_close(outbound_tx, stream_id, None, Some(err)).await;
        return;
    }

    let tmp_path = stage_dir.join(format!("push-{}.tmp", Uuid::new_v4().simple()));
    let mut file = match create_private_file(&tmp_path).await {
        Ok(f) => f,
        Err(err) => {
            let _ = send_stream_close(outbound_tx, stream_id, None, Some(err)).await;
            return;
        }
    };

    if send_json(outbound_tx, &NodeMessage::StreamReady { stream_id })
        .await
        .is_err()
    {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return;
    }

    let got_fin = loop {
        tokio::select! {
            () = cancel.cancelled() => break false,
            ev = in_rx.recv() => match ev {
                Some(NodeStreamInbound::Data(bytes)) => {
                    if let Err(e) = file.write_all(&bytes).await {
                        let _ = tokio::fs::remove_file(&tmp_path).await;
                        let _ = send_stream_close(
                            outbound_tx,
                            stream_id,
                            None,
                            Some(RpcError::backend(format!("Staging write failed: {e}"), None)),
                        )
                        .await;
                        return;
                    }
                }
                Some(NodeStreamInbound::Fin) => break true,
                Some(NodeStreamInbound::Close) | None => break false,
            }
        }
    };

    if !got_fin {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return;
    }

    if let Err(e) = file.flush().await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let _ = send_stream_close(
            outbound_tx,
            stream_id,
            None,
            Some(RpcError::backend(
                format!("Staging flush failed: {e}"),
                None,
            )),
        )
        .await;
        return;
    }
    drop(file);

    let res = runner
        .push_staged_file(backend_ref, &tmp_path, guest_path)
        .await;
    let _ = tokio::fs::remove_file(&tmp_path).await;

    match res {
        Ok(bytes) => {
            let _ = send_stream_close(outbound_tx, stream_id, Some(bytes), None).await;
        }
        Err(err) => {
            let _ = send_stream_close(outbound_tx, stream_id, None, Some(err)).await;
        }
    }
}

async fn handle_pull_file_stream(
    stream_id: u32,
    backend_ref: &str,
    guest_path: &str,
    max_bytes: u64,
    outbound: &NodeOutbound,
    runner: &dyn TartRunner,
    cancel: CancellationToken,
) {
    let cap = max_bytes;
    let stage_dir = match runner.checked_staging_dir(backend_ref) {
        Ok(d) => d,
        Err(err) => {
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
            return;
        }
    };
    if let Err(err) = ensure_private_dir(&stage_dir).await {
        let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
        return;
    }
    let tmp_path = stage_dir.join(format!("pull-{}.tmp", Uuid::new_v4().simple()));

    let total = match runner
        .pull_to_staged_file(backend_ref, guest_path, &tmp_path)
        .await
    {
        Ok(n) => n,
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
            return;
        }
    };

    if total > cap {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let _ = send_stream_close(
            &outbound.control,
            stream_id,
            None,
            Some(RpcError::invalid(
                format!(
                    "Guest file {guest_path} ({total} bytes) exceeds the {cap} byte pull stream limit"
                ),
                Some("Pull a smaller file or increase max_bytes."),
            )),
        )
        .await;
        return;
    }

    let mut file = match tokio::fs::File::open(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let _ = send_stream_close(
                &outbound.control,
                stream_id,
                None,
                Some(RpcError::backend(
                    format!("Couldn't open pulled file: {e}"),
                    None,
                )),
            )
            .await;
            return;
        }
    };

    if send_json(&outbound.control, &NodeMessage::StreamReady { stream_id })
        .await
        .is_err()
    {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return;
    }

    let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];
    let mut sent = 0u64;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        match file.read(&mut buf).await {
            Ok(0) => {
                // Send clean EOF on the data lane so it cannot overtake trailing chunks.
                let _ = send_stream_close(&outbound.data, stream_id, Some(total), None).await;
                break;
            }
            Ok(n) => {
                sent = sent.saturating_add(n as u64);
                if sent > cap {
                    let _ = send_stream_close(
                        &outbound.control,
                        stream_id,
                        None,
                        Some(RpcError::invalid(
                            format!(
                                "Guest file {guest_path} exceeded the {cap} byte pull stream limit"
                            ),
                            None,
                        )),
                    )
                    .await;
                    break;
                }
                let frame = encode_stream_frame(stream_id, &buf[..n]);
                if outbound.data.send(WsFrame::Binary(frame)).await.is_err() {
                    break;
                }
            }
            Err(e) => {
                let _ = send_stream_close(
                    &outbound.control,
                    stream_id,
                    None,
                    Some(RpcError::backend(
                        format!("Error reading pulled file: {e}"),
                        None,
                    )),
                )
                .await;
                break;
            }
        }
    }
    let _ = tokio::fs::remove_file(&tmp_path).await;
}

pub(super) async fn send_json(tx: &mpsc::Sender<WsFrame>, msg: &NodeMessage) -> Result<(), ()> {
    let text = serde_json::to_string(msg).map_err(|_| ())?;
    tx.send(WsFrame::Text(text)).await.map_err(|_| ())
}

async fn send_stream_close(
    tx: &mpsc::Sender<WsFrame>,
    stream_id: u32,
    bytes_transferred: Option<u64>,
    error: Option<RpcError>,
) -> Result<(), ()> {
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
