//! Worker-side multiplexed binary stream handlers with per-stream credit flow control:
//! SSRF-safe console TCP relays (`StreamTarget::Console`) and private `0600` staged guest file
//! transfers (`StreamTarget::PushFile` and `StreamTarget::PullFile`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use bytes::Bytes;
use lab_core::{ConsoleProtocol, Provider};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::ConsoleDialer;
use crate::protocol::{
    DEFAULT_MAX_SCREENSHOT_BYTES, MAX_STREAM_CHUNK_BYTES, NodeMessage, RpcError, StreamTarget,
    WsFrame, encode_stream_frame,
};
use crate::session::{saturating_sub_atomic, send_json};

#[derive(Clone)]
pub(super) struct NodeOutbound {
    pub(super) control: mpsc::Sender<WsFrame>,
    pub(super) data: mpsc::Sender<WsFrame>,
}

pub(super) enum NodeStreamInbound {
    Data(Bytes),
    Fin,
    Close,
}

pub(super) struct NodeStreamSlot {
    pub(super) in_tx: mpsc::UnboundedSender<NodeStreamInbound>,
    pub(super) send_credits: Arc<Semaphore>,
    pub(super) inbound_queued: Arc<AtomicU64>,
    pub(super) fin_seen: bool,
}

struct TempFileCleanup {
    path: PathBuf,
    armed: bool,
}

impl TempFileCleanup {
    const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stream router forwards stream id, channels, flow-control budgets, provider, dialer, staging dir, and cancellation"
)]
pub(super) async fn handle_stream(
    stream_id: u32,
    target: StreamTarget,
    in_rx: mpsc::UnboundedReceiver<NodeStreamInbound>,
    outbound: NodeOutbound,
    send_credits: Arc<Semaphore>,
    inbound_queued: Arc<AtomicU64>,
    credit_window: u32,
    provider: Arc<dyn Provider>,
    dialer: Arc<dyn ConsoleDialer>,
    staging_dir: PathBuf,
    cancel: CancellationToken,
) {
    match target {
        StreamTarget::Console {
            backend_ref,
            protocol,
        } => {
            handle_console_stream(
                stream_id,
                &backend_ref,
                protocol,
                in_rx,
                &outbound,
                &send_credits,
                &inbound_queued,
                credit_window,
                dialer.as_ref(),
                cancel,
            )
            .await;
        }
        StreamTarget::PushFile {
            backend_ref,
            guest_path,
            size_bytes,
        } => {
            handle_push_file_stream(
                stream_id,
                &backend_ref,
                &guest_path,
                size_bytes,
                in_rx,
                &outbound.control,
                &inbound_queued,
                credit_window,
                provider.as_ref(),
                &staging_dir,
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
                in_rx,
                &outbound,
                &send_credits,
                credit_window,
                provider.as_ref(),
                &staging_dir,
                cancel,
            )
            .await;
        }
        StreamTarget::Screenshot { backend_ref } => {
            handle_screenshot_stream(
                stream_id,
                &backend_ref,
                in_rx,
                &outbound,
                &send_credits,
                credit_window,
                provider.as_ref(),
                cancel,
            )
            .await;
        }
    }
}

async fn send_credited_chunk(
    stream_id: u32,
    payload: &[u8],
    send_credits: &Semaphore,
    credit_window: u32,
    data_tx: &mpsc::Sender<WsFrame>,
    cancel: &CancellationToken,
) -> Result<(), ()> {
    let max_piece = MAX_STREAM_CHUNK_BYTES.min(credit_window as usize).max(1);
    for piece in payload.chunks(max_piece) {
        let need = u32::try_from(piece.len()).unwrap_or(u32::MAX);
        let credit_permit = tokio::select! {
            () = cancel.cancelled() => return Err(()),
            res = send_credits.acquire_many(need) => res.map_err(|_| ())?,
        };
        let tx_permit = tokio::select! {
            () = cancel.cancelled() => return Err(()),
            res = data_tx.reserve() => res.map_err(|_| ())?,
        };

        let frame = encode_stream_frame(stream_id, piece);
        credit_permit.forget();
        tx_permit.send(WsFrame::Binary(frame));
    }
    Ok(())
}

async fn replenish_rx_credits(
    stream_id: u32,
    unacked: &mut u64,
    credit_window: u32,
    control_tx: &mpsc::Sender<WsFrame>,
    cancel: &CancellationToken,
) -> Result<(), ()> {
    let threshold = (u64::from(credit_window) / 4).max(1);
    if *unacked < threshold {
        return Ok(());
    }
    while *unacked > 0 {
        let permit = tokio::select! {
            () = cancel.cancelled() => return Err(()),
            res = control_tx.reserve() => res.map_err(|_| ())?,
        };
        let grant = u32::try_from(*unacked).unwrap_or(u32::MAX);
        let msg = NodeMessage::StreamCredit {
            stream_id,
            bytes: grant,
        };
        let text = serde_json::to_string(&msg).map_err(|_| ())?;
        *unacked -= u64::from(grant);
        permit.send(WsFrame::Text(text));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "console stream handler keeps bidirectional channels, credit budgets, dialer, and cancellation explicit"
)]
async fn handle_console_stream(
    stream_id: u32,
    backend_ref: &str,
    protocol: ConsoleProtocol,
    mut in_rx: mpsc::UnboundedReceiver<NodeStreamInbound>,
    outbound: &NodeOutbound,
    send_credits: &Semaphore,
    inbound_queued: &AtomicU64,
    credit_window: u32,
    dialer: &dyn ConsoleDialer,
    cancel: CancellationToken,
) {
    let tcp = match dialer.dial_console(backend_ref, protocol).await {
        Ok(s) => s,
        Err(e) => {
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(e)).await;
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
    let max_read = MAX_STREAM_CHUNK_BYTES.min(credit_window as usize).max(1);
    let stream_cancel = cancel.child_token();

    // Run TCP->WS and WS->TCP concurrently so backpressure on outbound `send_credits` never
    // starves inbound draining and `StreamCredit` replenishment (preventing >credit_window
    // bidirectional deadlock).
    let tcp_to_ws = async {
        let mut buf = vec![0u8; max_read];
        loop {
            let read_res = tokio::select! {
                () = stream_cancel.cancelled() => break,
                res = tcp_read.read(&mut buf) => res,
            };
            match read_res {
                Ok(0) => {
                    // Send half-close on the data lane so it never overtakes trailing console frames
                    // and allows the reverse WS->TCP direction to finish draining cleanly.
                    let _ = send_json(&outbound.data, &NodeMessage::StreamFin { stream_id }).await;
                    break;
                }
                Ok(n) => {
                    if send_credited_chunk(
                        stream_id,
                        &buf[..n],
                        send_credits,
                        credit_window,
                        &outbound.data,
                        &stream_cancel,
                    )
                    .await
                    .is_err()
                    {
                        stream_cancel.cancel();
                        break;
                    }
                }
                Err(e) => {
                    let _ = send_stream_close(
                        &outbound.control,
                        stream_id,
                        None,
                        Some(RpcError::backend(
                            format!("local console read error: {e}"),
                            None,
                        )),
                    )
                    .await;
                    stream_cancel.cancel();
                    break;
                }
            }
        }
    };

    let ws_to_tcp = async {
        let mut unacked_rx = 0u64;
        loop {
            let inbound = tokio::select! {
                () = stream_cancel.cancelled() => break,
                ev = in_rx.recv() => ev,
            };
            match inbound {
                Some(NodeStreamInbound::Data(bytes)) => {
                    let len = bytes.len() as u64;
                    saturating_sub_atomic(inbound_queued, len);
                    let write_res = tokio::select! {
                        () = stream_cancel.cancelled() => break,
                        res = tcp_write.write_all(&bytes) => res,
                    };
                    if write_res.is_err() {
                        let _ = send_stream_close(&outbound.control, stream_id, None, None).await;
                        stream_cancel.cancel();
                        break;
                    }
                    unacked_rx = unacked_rx.saturating_add(len);
                    if replenish_rx_credits(
                        stream_id,
                        &mut unacked_rx,
                        credit_window,
                        &outbound.control,
                        &stream_cancel,
                    )
                    .await
                    .is_err()
                    {
                        stream_cancel.cancel();
                        break;
                    }
                }
                Some(NodeStreamInbound::Fin) => {
                    let _ = tcp_write.shutdown().await;
                    break;
                }
                Some(NodeStreamInbound::Close) | None => {
                    let _ = tcp_write.shutdown().await;
                    stream_cancel.cancel();
                    break;
                }
            }
        }
    };

    tokio::join!(tcp_to_ws, ws_to_tcp);
    if !stream_cancel.is_cancelled() {
        let _ = send_stream_close(&outbound.data, stream_id, None, None).await;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "file push stream keeps target metadata, channels, flow-control budgets, provider, staging dir, and cancellation explicit"
)]
async fn handle_push_file_stream(
    stream_id: u32,
    backend_ref: &str,
    guest_path: &str,
    declared_size: u64,
    mut in_rx: mpsc::UnboundedReceiver<NodeStreamInbound>,
    control_tx: &mpsc::Sender<WsFrame>,
    inbound_queued: &AtomicU64,
    credit_window: u32,
    provider: &dyn Provider,
    staging_dir: &Path,
    cancel: CancellationToken,
) {
    if let Err(err) = ensure_private_dir(staging_dir).await {
        let _ = send_stream_close(control_tx, stream_id, None, Some(err)).await;
        return;
    }

    let tmp_path = staging_dir.join(format!("push-{}.tmp", Uuid::new_v4().simple()));
    let mut file = match create_private_file(&tmp_path).await {
        Ok(f) => f,
        Err(err) => {
            let _ = send_stream_close(control_tx, stream_id, None, Some(err)).await;
            return;
        }
    };
    let mut tmp_cleanup = TempFileCleanup::new(tmp_path.clone());

    if send_json(control_tx, &NodeMessage::StreamReady { stream_id })
        .await
        .is_err()
    {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return;
    }

    let mut received = 0u64;
    let mut unacked_rx = 0u64;
    let got_fin = loop {
        tokio::select! {
            () = cancel.cancelled() => break false,
            ev = in_rx.recv() => match ev {
                Some(NodeStreamInbound::Data(bytes)) => {
                    let len = bytes.len() as u64;
                    saturating_sub_atomic(inbound_queued, len);
                    received = received.saturating_add(len);
                    if received > declared_size {
                        let _ = tokio::fs::remove_file(&tmp_path).await;
                        let _ = send_stream_close(
                            control_tx,
                            stream_id,
                            None,
                            Some(RpcError::invalid(
                                format!(
                                    "PushFile stream exceeded declared size ({received} > {declared_size} bytes)"
                                ),
                                None,
                            )),
                        )
                        .await;
                        return;
                    }
                    if let Err(e) = file.write_all(&bytes).await {
                        let _ = tokio::fs::remove_file(&tmp_path).await;
                        let _ = send_stream_close(
                            control_tx,
                            stream_id,
                            None,
                            Some(RpcError::backend(format!("Staging write failed: {e}"), None)),
                        )
                        .await;
                        return;
                    }
                    unacked_rx = unacked_rx.saturating_add(len);
                    if replenish_rx_credits(
                        stream_id,
                        &mut unacked_rx,
                        credit_window,
                        control_tx,
                        &cancel,
                    )
                    .await
                    .is_err()
                    {
                        break false;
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
            control_tx,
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

    let res = match provider.require_guest() {
        Ok(guest) => guest
            .push_file(backend_ref, &tmp_path, guest_path)
            .await
            .map_err(RpcError::from),
        Err(err) => Err(RpcError::from(err)),
    };
    let _ = tokio::fs::remove_file(&tmp_path).await;
    tmp_cleanup.disarm();

    match res {
        Ok(bytes) => {
            let _ = send_stream_close(control_tx, stream_id, Some(bytes), None).await;
        }
        Err(err) => {
            let _ = send_stream_close(control_tx, stream_id, None, Some(err)).await;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "file pull stream keeps target metadata, size limit, channels, flow-control budgets, provider, staging dir, and cancellation explicit"
)]
async fn handle_pull_file_stream(
    stream_id: u32,
    backend_ref: &str,
    guest_path: &str,
    max_bytes: u64,
    mut in_rx: mpsc::UnboundedReceiver<NodeStreamInbound>,
    outbound: &NodeOutbound,
    send_credits: &Semaphore,
    credit_window: u32,
    provider: &dyn Provider,
    staging_dir: &Path,
    cancel: CancellationToken,
) {
    if let Err(err) = ensure_private_dir(staging_dir).await {
        let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
        return;
    }
    let tmp_path = staging_dir.join(format!("pull-{}.tmp", Uuid::new_v4().simple()));
    let staged_handle = match create_private_file(&tmp_path).await {
        Ok(f) => f,
        Err(err) => {
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
            return;
        }
    };
    drop(staged_handle);
    let mut tmp_cleanup = TempFileCleanup::new(tmp_path.clone());

    let total = match match provider.require_guest() {
        Ok(guest) => guest
            .pull_file(backend_ref, guest_path, &tmp_path)
            .await
            .map_err(RpcError::from),
        Err(err) => Err(RpcError::from(err)),
    } {
        Ok(n) => n,
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
            return;
        }
    };

    if total > max_bytes {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let _ = send_stream_close(
            &outbound.control,
            stream_id,
            None,
            Some(RpcError::invalid(
                format!(
                    "Guest file {guest_path} ({total} bytes) exceeds the {max_bytes} byte pull stream limit"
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

    let max_read = MAX_STREAM_CHUNK_BYTES.min(credit_window as usize).max(1);
    let mut buf = vec![0u8; max_read];
    let mut sent = 0u64;
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            ctrl = in_rx.recv() => {
                if matches!(ctrl, Some(NodeStreamInbound::Close) | None) {
                    break;
                }
            }
            read_res = file.read(&mut buf) => {
                match read_res {
                    Ok(0) => {
                        // Send clean EOF on the data lane so it cannot overtake trailing chunks.
                        let _ = send_stream_close(&outbound.data, stream_id, Some(total), None).await;
                        break;
                    }
                    Ok(n) => {
                        sent = sent.saturating_add(n as u64);
                        if sent > max_bytes {
                            let _ = send_stream_close(
                                &outbound.control,
                                stream_id,
                                None,
                                Some(RpcError::invalid(
                                    format!(
                                        "Guest file {guest_path} exceeded the {max_bytes} byte pull stream limit"
                                    ),
                                    None,
                                )),
                            )
                            .await;
                            break;
                        }
                        if send_credited_chunk(
                            stream_id,
                            &buf[..n],
                            send_credits,
                            credit_window,
                            &outbound.data,
                            &cancel,
                        )
                        .await
                        .is_err()
                        {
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
        }
    }
    let _ = tokio::fs::remove_file(&tmp_path).await;
    tmp_cleanup.disarm();
}

#[expect(
    clippy::too_many_arguments,
    reason = "screenshot stream keeps stream id, channels, flow-control budgets, provider, and cancellation explicit"
)]
async fn handle_screenshot_stream(
    stream_id: u32,
    backend_ref: &str,
    mut in_rx: mpsc::UnboundedReceiver<NodeStreamInbound>,
    outbound: &NodeOutbound,
    send_credits: &Semaphore,
    credit_window: u32,
    provider: &dyn Provider,
    cancel: CancellationToken,
) {
    let bytes = match match provider.require_cua() {
        Ok(cua) => cua.screenshot(backend_ref).await.map_err(RpcError::from),
        Err(err) => Err(RpcError::from(err)),
    } {
        Ok(b) => b,
        Err(err) => {
            let _ = send_stream_close(&outbound.control, stream_id, None, Some(err)).await;
            return;
        }
    };

    let total = bytes.len() as u64;
    if total > DEFAULT_MAX_SCREENSHOT_BYTES {
        let _ = send_stream_close(
            &outbound.control,
            stream_id,
            None,
            Some(RpcError::invalid(
                format!(
                    "Screenshot ({total} bytes) exceeds the {DEFAULT_MAX_SCREENSHOT_BYTES} byte stream limit"
                ),
                None,
            )),
        )
        .await;
        return;
    }

    if send_json(&outbound.control, &NodeMessage::StreamReady { stream_id })
        .await
        .is_err()
    {
        return;
    }

    let max_chunk = MAX_STREAM_CHUNK_BYTES.min(credit_window as usize).max(1);
    for chunk in bytes.chunks(max_chunk) {
        let send_fut = send_credited_chunk(
            stream_id,
            chunk,
            send_credits,
            credit_window,
            &outbound.data,
            &cancel,
        );
        tokio::pin!(send_fut);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                ctrl = in_rx.recv() => {
                    if matches!(ctrl, Some(NodeStreamInbound::Close) | None) {
                        return;
                    }
                    // Ignore spurious non-Close events (e.g. Fin/Data) without dropping `send_fut`.
                }
                res = &mut send_fut => {
                    if res.is_err() {
                        return;
                    }
                    break;
                }
            }
        }
    }

    // Send clean EOF on the data lane so it cannot overtake trailing screenshot chunks.
    let _ = send_stream_close(&outbound.data, stream_id, Some(total), None).await;
}

async fn ensure_private_dir(path: &Path) -> Result<(), RpcError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't create staging dir: {e}"), None))?;
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't stat staging dir: {e}"), None))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(RpcError::invalid(
            format!(
                "Refusing non-directory or symlink staging dir {}",
                path.display()
            ),
            None,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let my_uid = rustix::process::geteuid().as_raw();
        if meta.uid() != my_uid {
            return Err(RpcError::forbidden(
                format!(
                    "Staging dir {} is not owned by current user (uid {})",
                    path.display(),
                    my_uid
                ),
                None,
            ));
        }
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| {
                RpcError::backend(
                    format!("Couldn't set 0700 permissions on staging dir: {e}"),
                    None,
                )
            })?;
    }
    Ok(())
}

async fn create_private_file(path: &Path) -> Result<tokio::fs::File, RpcError> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .await
        .map_err(|e| RpcError::backend(format!("Couldn't create staging file: {e}"), None))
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
