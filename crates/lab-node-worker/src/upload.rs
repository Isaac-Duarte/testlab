//! Resumable 64 MiB worker artifact uploader supporting both direct Cloudflare R2/S3
//! `PresignedMultipart` uploads and `LocalFS` `Chunked` `PATCH` uploads (§6.4).
//!
//! Security & reliability invariants:
//! - Control-plane calls (`POST /api/node/artifacts/uploads`, `POST .../parts`, `HEAD`, `PATCH`,
//!   `POST .../complete`) go strictly over `control_client` with `Authorization: Bearer ...` and
//!   `redirect::Policy::none()`.
//! - Direct R2/S3 `UploadPart` `PUT`s go strictly over `object_client` (zero auth headers,
//!   `redirect::Policy::none()`, [`lab_ssrf::SafeDnsResolver`], pinned to
//!   `Welcome.artifact_storage_origin`), capturing each part's `ETag` and re-signing on `403`
//!   expiry.
//! - Fixed uniform `part_size_bytes` (64 MiB in production) satisfies Cloudflare R2 error `10048`
//!   and Cloudflare Free's 100 MiB body limit.
//! - Cooperative [`CancellationToken`] + [`TransferObserver`] progress/log streaming + `backon`
//!   jittered retries.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use lab_core::node::{
    CompleteUploadRequest, CompletedPart, SignPartsRequest, SignPartsResponse, StartUploadRequest,
    StartUploadResponse, UploadMode, UploadPurpose,
};
use lab_core::{LabError, LabResult};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::{
    ArtifactHttpClients, TransferObserver, effective_retry_delay, format_controller_error,
    normalize_sha256, parse_retry_after, read_bounded_error_body as read_bounded_error_body_cap,
    sha256_file, sleep_cancellable,
};
use lab_node_proto::protocol::{DEFAULT_ARTIFACT_CHUNK_BYTES, UploadedArtifact};

/// Default number of presigned `UploadPart` URLs requested per `POST .../parts` batch.
pub const DEFAULT_PARTS_BATCH_SIZE: usize = 16;
/// Maximum allowed upload part size (256 MiB) to prevent OOM allocations from bogus responses.
const MAX_UPLOAD_PART_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum bytes read from HTTP error response bodies.
const MAX_ERROR_BODY_BYTES: usize = 4096;

/// Specification for uploading a local file (flattened golden disk or archive `.tar`) to `labd`.
#[derive(Debug, Clone)]
pub struct UploadSpec {
    pub file_path: PathBuf,
    pub purpose: UploadPurpose,
    pub grant_id: Uuid,
    pub max_bytes: u64,
    /// Optional pre-computed SHA-256 hex digest; computed automatically if `None`.
    pub sha256: Option<String>,
    pub file_name: Option<String>,
    /// Number of part URLs to batch per `POST .../parts` request in `PresignedMultipart` mode.
    pub parts_batch_size: usize,
}

impl UploadSpec {
    /// Construct an [`UploadSpec`] with default batch sizing.
    pub fn new(
        file_path: impl Into<PathBuf>,
        purpose: UploadPurpose,
        grant_id: Uuid,
        max_bytes: u64,
    ) -> Self {
        Self {
            file_path: file_path.into(),
            purpose,
            grant_id,
            max_bytes,
            sha256: None,
            file_name: None,
            parts_batch_size: DEFAULT_PARTS_BATCH_SIZE,
        }
    }
}

/// Upload `spec.file_path` using `labd`'s unified resumable upload protocol
/// (`UploadMode::PresignedMultipart` for R2/S3 or `UploadMode::Chunked` for `LocalFS`).
pub async fn upload_artifact(
    clients: &ArtifactHttpClients,
    spec: &UploadSpec,
    observer: &TransferObserver,
    cancel: &CancellationToken,
) -> LabResult<UploadedArtifact> {
    if cancel.is_cancelled() {
        return Err(LabError::backend("Artifact upload cancelled", None));
    }

    let meta = tokio::fs::symlink_metadata(&spec.file_path)
        .await
        .map_err(|e| {
            LabError::backend(
                format!(
                    "Couldn't stat upload file {}: {e}",
                    spec.file_path.display()
                ),
                None,
            )
        })?;
    if !meta.file_type().is_file() {
        return Err(LabError::invalid(
            format!(
                "Upload source {} is not a regular file",
                spec.file_path.display()
            ),
            None,
        ));
    }
    let size_bytes = meta.len();
    if spec.max_bytes > 0 && size_bytes > spec.max_bytes {
        return Err(LabError::Capacity {
            message: format!(
                "Artifact size ({size_bytes} bytes) exceeds upload grant limit ({} bytes)",
                spec.max_bytes
            ),
            hint: None,
        });
    }

    let sha256 = if let Some(existing) = &spec.sha256 {
        normalize_sha256(existing)?
    } else {
        observer.log("Computing SHA-256 before upload");
        let (digest, _) = sha256_file(&spec.file_path, cancel).await?;
        digest
    };

    // 1. Start upload session on controller.
    let start_req = StartUploadRequest {
        purpose: spec.purpose,
        grant_id: Some(spec.grant_id),
        catalog_id: None,
        pack_id: None,
        profile_id: None,
        os: None,
        name: None,
        description: None,
        file_name: spec.file_name.clone().or_else(|| {
            spec.file_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        }),
        size_bytes,
        sha256: Some(sha256.clone()),
        required_node_labels: Vec::new(),
    };

    let start_resp = start_upload_session(clients, &start_req, cancel).await?;
    let raw_part_size = if start_resp.part_size_bytes > 0 {
        start_resp.part_size_bytes
    } else {
        let configured = clients.artifact_chunk_bytes();
        if configured > 0 {
            configured
        } else {
            DEFAULT_ARTIFACT_CHUNK_BYTES
        }
    };
    let part_size = raw_part_size.clamp(1, MAX_UPLOAD_PART_BYTES);

    observer.log(format!(
        "Uploading {} ({:.1} MiB, mode={:?}, part={} MiB)",
        &sha256[..12],
        size_bytes as f64 / (1024.0 * 1024.0),
        start_resp.mode,
        part_size.div_ceil(1024 * 1024),
    ));

    let completed_parts = match start_resp.mode {
        UploadMode::PresignedMultipart => {
            upload_presigned_multipart(
                clients,
                &spec.file_path,
                start_resp.upload_id,
                size_bytes,
                part_size,
                spec.parts_batch_size.max(1),
                observer,
                cancel,
            )
            .await?
        }
        UploadMode::Chunked => {
            upload_chunked(
                clients,
                &spec.file_path,
                start_resp.upload_id,
                size_bytes,
                part_size.min(DEFAULT_ARTIFACT_CHUNK_BYTES),
                observer,
                cancel,
            )
            .await?;
            Vec::new()
        }
    };

    // 3. Finalize upload on controller.
    let complete_req = CompleteUploadRequest {
        sha256: sha256.clone(),
        parts: completed_parts,
    };
    complete_upload_session(clients, start_resp.upload_id, &complete_req, cancel).await?;

    observer.progress(1.0);
    Ok(UploadedArtifact {
        upload_id: start_resp.upload_id.to_string(),
        sha256,
        size_bytes,
        export: None,
    })
}

async fn send_control_json_with_retry<T: Serialize + Sync>(
    clients: &ArtifactHttpClients,
    method: reqwest::Method,
    path: &str,
    payload: &T,
    action: &str,
    network_err_prefix: &str,
    cancel: &CancellationToken,
) -> LabResult<reqwest::Response> {
    let mut backoff = clients.retry_backoff();

    loop {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Artifact upload cancelled", None));
        }

        let send_res = tokio::select! {
            r = clients.control_request(method.clone(), path).json(payload).send() => r,
            () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
        };

        match send_res {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp)
                if resp.status() == StatusCode::TOO_MANY_REQUESTS
                    || resp.status().is_server_error() =>
            {
                let status = resp.status();
                let retry_after = (status == StatusCode::TOO_MANY_REQUESTS)
                    .then(|| parse_retry_after(resp.headers()))
                    .flatten();
                let Some(delay) = backoff.next() else {
                    let body = read_bounded_error_body(resp, cancel).await;
                    return Err(format_controller_error(action, status, &body));
                };
                let wait = effective_retry_delay(delay, retry_after);
                tracing::warn!(
                    path,
                    %status,
                    delay_ms = wait.as_millis(),
                    "transient controller upload control-plane error; retrying"
                );
                sleep_cancellable(wait, cancel, "Artifact upload cancelled").await?;
            }
            Ok(resp) => {
                let status = resp.status();
                let body = read_bounded_error_body(resp, cancel).await;
                return Err(format_controller_error(action, status, &body));
            }
            Err(e) => {
                let Some(delay) = backoff.next() else {
                    return Err(LabError::backend(
                        format!("{network_err_prefix}: {e}"),
                        None,
                    ));
                };
                tracing::warn!(
                    path,
                    error = %e,
                    delay_ms = delay.as_millis(),
                    "transient controller upload network error; retrying"
                );
                sleep_cancellable(delay, cancel, "Artifact upload cancelled").await?;
            }
        }
    }
}

async fn start_upload_session(
    clients: &ArtifactHttpClients,
    req: &StartUploadRequest,
    cancel: &CancellationToken,
) -> LabResult<StartUploadResponse> {
    let resp = send_control_json_with_retry(
        clients,
        reqwest::Method::POST,
        "/api/node/artifacts/uploads",
        req,
        "Controller rejected upload start",
        "Failed to start artifact upload",
        cancel,
    )
    .await?;
    resp.json::<StartUploadResponse>().await.map_err(|e| {
        LabError::backend(
            format!("Invalid StartUploadResponse from controller: {e}"),
            None,
        )
    })
}

async fn request_signed_parts(
    clients: &ArtifactHttpClients,
    upload_id: Uuid,
    part_numbers: &[u32],
    cancel: &CancellationToken,
) -> LabResult<SignPartsResponse> {
    let path = format!("/api/node/artifacts/uploads/{upload_id}/parts");
    let body = SignPartsRequest {
        part_numbers: part_numbers.to_vec(),
    };
    let resp = send_control_json_with_retry(
        clients,
        reqwest::Method::POST,
        &path,
        &body,
        "Controller rejected presigned part request",
        "Failed requesting presigned part URLs",
        cancel,
    )
    .await?;
    resp.json::<SignPartsResponse>().await.map_err(|e| {
        LabError::backend(
            format!("Invalid SignPartsResponse from controller: {e}"),
            None,
        )
    })
}

async fn complete_upload_session(
    clients: &ArtifactHttpClients,
    upload_id: Uuid,
    req: &CompleteUploadRequest,
    cancel: &CancellationToken,
) -> LabResult<()> {
    let path = format!("/api/node/artifacts/uploads/{upload_id}/complete");
    let _resp = send_control_json_with_retry(
        clients,
        reqwest::Method::POST,
        &path,
        req,
        "Controller rejected upload completion",
        "Failed completing artifact upload",
        cancel,
    )
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "multipart upload keeps client, grant, file metadata, observer, and cancellation explicit"
)]
async fn upload_presigned_multipart(
    clients: &ArtifactHttpClients,
    file_path: &Path,
    upload_id: Uuid,
    size_bytes: u64,
    part_size: u64,
    batch_size: usize,
    observer: &TransferObserver,
    cancel: &CancellationToken,
) -> LabResult<Vec<CompletedPart>> {
    let total_parts: u32 = if size_bytes == 0 {
        1
    } else {
        let n = size_bytes.div_ceil(part_size);
        u32::try_from(n).map_err(|_| {
            LabError::invalid(
                format!("Upload requires too many parts ({n}) for part_size={part_size}"),
                None,
            )
        })?
    };
    if total_parts > 10_000 {
        return Err(LabError::invalid(
            format!("Upload requires {total_parts} parts, exceeding R2/S3 10,000-part limit"),
            None,
        ));
    }

    let mut completed = Vec::with_capacity(total_parts as usize);
    let mut uploaded_bytes = 0u64;
    let mut next_part = 1u32;

    while next_part <= total_parts {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Artifact upload cancelled", None));
        }

        let batch_end = (next_part
            .saturating_add(batch_size as u32)
            .saturating_sub(1))
        .min(total_parts);
        let part_numbers: Vec<u32> = (next_part..=batch_end).collect();
        let signed = request_signed_parts(clients, upload_id, &part_numbers, cancel).await?;

        let mut url_by_part: std::collections::HashMap<u32, String> = signed
            .parts
            .into_iter()
            .map(|p| (p.part_number, p.url))
            .collect();

        for part_number in part_numbers {
            let offset = u64::from(part_number - 1).saturating_mul(part_size);
            let len = size_bytes.saturating_sub(offset).min(part_size);
            let data = read_file_slice(file_path, offset, len as usize, cancel).await?;

            let mut current_url = url_by_part.remove(&part_number).ok_or_else(|| {
                LabError::backend(
                    format!("Controller omitted presigned URL for part {part_number}"),
                    None,
                )
            })?;

            let etag = put_single_part_with_retry(
                clients,
                upload_id,
                part_number,
                &mut current_url,
                data,
                cancel,
            )
            .await?;

            completed.push(CompletedPart { part_number, etag });
            uploaded_bytes = uploaded_bytes.saturating_add(len);
            if size_bytes > 0 {
                observer.progress((uploaded_bytes as f64 / size_bytes as f64) as f32);
            }
        }

        next_part = batch_end.saturating_add(1);
    }

    Ok(completed)
}

async fn put_single_part_with_retry(
    clients: &ArtifactHttpClients,
    upload_id: Uuid,
    part_number: u32,
    current_url: &mut String,
    data: Bytes,
    cancel: &CancellationToken,
) -> LabResult<String> {
    let mut backoff = clients.retry_backoff();

    loop {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Artifact upload cancelled", None));
        }

        // Validate origin pin + zero-auth object_client on every PUT attempt.
        let req = clients
            .object_request(reqwest::Method::PUT, current_url)?
            .header(CONTENT_LENGTH, data.len())
            .body(data.clone());

        let send_res = tokio::select! {
            r = req.send() => r,
            () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
        };

        match send_res {
            Ok(resp) if resp.status().is_success() => {
                let etag = resp
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        LabError::backend(
                            format!("Object storage omitted ETag header for part {part_number}"),
                            Some("Verify R2/S3 ExposeHeaders includes ETag."),
                        )
                    })?;
                return Ok(etag.to_owned());
            }
            Ok(resp) if resp.status() == StatusCode::FORBIDDEN => {
                // Presigned part URL expired: re-sign just this part number and retry.
                let Some(delay) = backoff.next() else {
                    return Err(LabError::backend(
                        format!("Part {part_number} upload failed with 403 after retries"),
                        None,
                    ));
                };
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                }
                let refreshed =
                    request_signed_parts(clients, upload_id, &[part_number], cancel).await?;
                if let Some(p) = refreshed
                    .parts
                    .into_iter()
                    .find(|p| p.part_number == part_number)
                {
                    *current_url = p.url;
                } else {
                    return Err(LabError::backend(
                        format!(
                            "Controller omitted refreshed presigned URL for part {part_number}"
                        ),
                        None,
                    ));
                }
            }
            Ok(resp) if resp.status().is_redirection() => {
                return Err(LabError::forbidden(
                    format!(
                        "Object storage returned unexpected redirect ({}) for part {part_number}",
                        resp.status()
                    ),
                    None,
                ));
            }
            Ok(resp)
                if resp.status() == StatusCode::TOO_MANY_REQUESTS
                    || resp.status().is_server_error() =>
            {
                let status = resp.status();
                let retry_after = (status == StatusCode::TOO_MANY_REQUESTS)
                    .then(|| parse_retry_after(resp.headers()))
                    .flatten();
                let Some(delay) = backoff.next() else {
                    return Err(LabError::backend(
                        format!(
                            "Part {part_number} upload failed with HTTP {status} after retries"
                        ),
                        None,
                    ));
                };
                let wait = effective_retry_delay(delay, retry_after);
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                }
            }
            Ok(resp) => {
                let status = resp.status();
                let text = read_bounded_error_body(resp, cancel).await;
                return Err(LabError::backend(
                    format!(
                        "Part {part_number} upload rejected ({status}): {}",
                        text.trim()
                    ),
                    None,
                ));
            }
            Err(e) => {
                let Some(delay) = backoff.next() else {
                    return Err(LabError::backend(
                        format!("Part {part_number} upload network error after retries: {e}"),
                        None,
                    ));
                };
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                }
            }
        }
    }
}

async fn upload_chunked(
    clients: &ArtifactHttpClients,
    file_path: &Path,
    upload_id: Uuid,
    size_bytes: u64,
    chunk_size: u64,
    observer: &TransferObserver,
    cancel: &CancellationToken,
) -> LabResult<()> {
    let chunk_size = chunk_size.clamp(1, DEFAULT_ARTIFACT_CHUNK_BYTES);
    let mut offset = 0u64;
    // Keep retry budget across outer-loop iterations; reset ONLY when `offset` strictly advances
    // so repeated failures where `HEAD` returns the same `Upload-Offset` terminate cleanly.
    let mut backoff = clients.retry_backoff();

    while offset < size_bytes {
        if cancel.is_cancelled() {
            return Err(LabError::backend("Artifact upload cancelled", None));
        }

        let len = size_bytes.saturating_sub(offset).min(chunk_size);
        let (chunk, chunk_sha) =
            read_file_slice_with_sha256(file_path, offset, len as usize, cancel).await?;

        loop {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Artifact upload cancelled", None));
            }

            let path = format!("/api/node/artifacts/uploads/{upload_id}?offset={offset}");
            let req = clients
                .control_request(reqwest::Method::PATCH, &path)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, chunk.len())
                .header("X-Chunk-Sha256", &chunk_sha)
                .body(chunk.clone());

            let send_res = tokio::select! {
                r = req.send() => r,
                () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
            };

            match send_res {
                Ok(resp) if resp.status().is_success() => {
                    offset = offset.saturating_add(len);
                    backoff = clients.retry_backoff();
                    if size_bytes > 0 {
                        observer.progress((offset as f64 / size_bytes as f64) as f32);
                    }
                    break;
                }
                Ok(resp) if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
                    let status = resp.status();
                    let retry_after = parse_retry_after(resp.headers());
                    let Some(delay) = backoff.next() else {
                        let text = read_bounded_error_body(resp, cancel).await;
                        return Err(format_controller_error(
                            &format!("Chunk upload at offset {offset} failed after retries"),
                            status,
                            &text,
                        ));
                    };
                    let wait = effective_retry_delay(delay, retry_after);
                    observer.log(format!("Chunk upload rate-limited ({status}); retrying..."));
                    // Skip the HEAD resume probe on 429: the server rejected PATCH before writing.
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                    }
                }
                Ok(resp)
                    if resp.status() == StatusCode::CONFLICT || resp.status().is_server_error() =>
                {
                    let status = resp.status();
                    let Some(delay) = backoff.next() else {
                        return Err(LabError::backend(
                            format!(
                                "Chunk upload at offset {offset} failed ({status}) after retries"
                            ),
                            None,
                        ));
                    };
                    observer.log(format!(
                        "Chunk upload interrupted ({status}); querying resume offset..."
                    ));
                    match sleep_and_sync_chunk_offset(
                        clients, upload_id, size_bytes, offset, delay, cancel,
                    )
                    .await?
                    {
                        ChunkSync::Advanced(next) => {
                            offset = next;
                            backoff = clients.retry_backoff();
                            break;
                        }
                        ChunkSync::Changed(next) => {
                            offset = next;
                            break;
                        }
                        ChunkSync::Unchanged => {}
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    let text = read_bounded_error_body(resp, cancel).await;
                    return Err(format_controller_error(
                        &format!("Chunk upload at offset {offset} rejected"),
                        status,
                        &text,
                    ));
                }
                Err(e) => {
                    let Some(delay) = backoff.next() else {
                        return Err(LabError::backend(
                            format!(
                                "Chunk upload network error at offset {offset} after retries: {e}"
                            ),
                            None,
                        ));
                    };
                    observer.log(format!(
                        "Chunk upload disconnected ({e}); querying resume offset..."
                    ));
                    match sleep_and_sync_chunk_offset(
                        clients, upload_id, size_bytes, offset, delay, cancel,
                    )
                    .await?
                    {
                        ChunkSync::Advanced(next) => {
                            offset = next;
                            backoff = clients.retry_backoff();
                            break;
                        }
                        ChunkSync::Changed(next) => {
                            offset = next;
                            break;
                        }
                        ChunkSync::Unchanged => {}
                    }
                }
            }
        }
    }

    Ok(())
}

enum ChunkSync {
    Advanced(u64),
    Changed(u64),
    Unchanged,
}

/// Sleep `delay` (cancellable) and query `HEAD` to synchronize the chunked upload offset with the
/// controller's committed byte count.
async fn sleep_and_sync_chunk_offset(
    clients: &ArtifactHttpClients,
    upload_id: Uuid,
    size_bytes: u64,
    current_offset: u64,
    delay: std::time::Duration,
    cancel: &CancellationToken,
) -> LabResult<ChunkSync> {
    sleep_cancellable(delay, cancel, "Artifact upload cancelled").await?;
    if let Ok(server_offset) = query_chunked_resume_offset(clients, upload_id, cancel).await {
        let next_offset = server_offset.min(size_bytes);
        if next_offset > current_offset {
            return Ok(ChunkSync::Advanced(next_offset));
        }
        if next_offset != current_offset {
            return Ok(ChunkSync::Changed(next_offset));
        }
    }
    Ok(ChunkSync::Unchanged)
}

/// Query `HEAD /api/node/artifacts/uploads/{upload_id}` for the server's committed byte offset
/// so `LocalFS` chunked uploads resume cleanly after a mid-transfer disconnect.
async fn query_chunked_resume_offset(
    clients: &ArtifactHttpClients,
    upload_id: Uuid,
    cancel: &CancellationToken,
) -> LabResult<u64> {
    let path = format!("/api/node/artifacts/uploads/{upload_id}");
    let resp = tokio::select! {
        r = clients.control_request(reqwest::Method::HEAD, &path).send() => {
            r.map_err(|e| LabError::backend(format!("HEAD upload resume check failed: {e}"), None))?
        }
        () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
    };
    if !resp.status().is_success() {
        return Err(LabError::backend(
            format!("HEAD upload resume returned {}", resp.status()),
            None,
        ));
    }
    for header_name in ["Upload-Offset", "X-Upload-Offset", "X-Written-Bytes"] {
        if let Some(val) = resp
            .headers()
            .get(header_name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            return Ok(val);
        }
    }
    Err(LabError::backend(
        "Controller HEAD response omitted Upload-Offset header",
        None,
    ))
}

async fn read_bounded_error_body(resp: reqwest::Response, cancel: &CancellationToken) -> String {
    read_bounded_error_body_cap(resp, MAX_ERROR_BODY_BYTES, cancel).await
}

async fn read_file_slice(
    path: &Path,
    offset: u64,
    len: usize,
    cancel: &CancellationToken,
) -> LabResult<Bytes> {
    if cancel.is_cancelled() {
        return Err(LabError::backend("Artifact upload cancelled", None));
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> LabResult<Bytes> {
        let mut f = File::open(&path).map_err(|e| {
            LabError::backend(format!("Couldn't open {}: {e}", path.display()), None)
        })?;
        f.seek(SeekFrom::Start(offset)).map_err(|e| {
            LabError::backend(format!("Couldn't seek {}: {e}", path.display()), None)
        })?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf).map_err(|e| {
            LabError::backend(
                format!("Couldn't read slice from {}: {e}", path.display()),
                None,
            )
        })?;
        Ok(Bytes::from(buf))
    })
    .await
    .map_err(|e| LabError::backend(format!("read slice task panicked: {e}"), None))?
}

async fn read_file_slice_with_sha256(
    path: &Path,
    offset: u64,
    len: usize,
    cancel: &CancellationToken,
) -> LabResult<(Bytes, String)> {
    let bytes = read_file_slice(path, offset, len, cancel).await?;
    let sha = hex::encode(Sha256::digest(&bytes));
    Ok((bytes, sha))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{head, post, put};
    use axum::{Json, Router};
    use lab_core::ApiError;
    use lab_core::node::SignedPartUrl;
    use serde::Deserialize;
    use time::OffsetDateTime;
    use tokio::net::TcpListener;

    use super::*;
    use crate::cache::ArtifactClientConfig;

    struct MockServer {
        base: String,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_mock_server(app: Router) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockServer { base, handle }
    }

    fn fast_clients(
        base: &str,
        tok: &str,
        r2_origin: Option<&str>,
        max_retries: usize,
    ) -> ArtifactHttpClients {
        let mut cfg = ArtifactClientConfig::new(base, tok);
        if let Some(orig) = r2_origin {
            cfg.welcome_storage_origin = Some(orig.to_owned());
            cfg.allow_storage_origin = Some(orig.to_owned());
        }
        cfg.max_retries = max_retries;
        cfg.retry_min_delay = Duration::from_millis(1);
        cfg.retry_max_delay = Duration::from_millis(3);
        ArtifactHttpClients::new(cfg).unwrap()
    }

    fn write_tmp_file(name: &str, data: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(name);
        std::fs::write(&path, data).unwrap();
        (tmp, path)
    }

    fn start_resp(upload_id: Uuid, mode: UploadMode, part_size_bytes: u64) -> StartUploadResponse {
        StartUploadResponse {
            upload_id,
            mode,
            part_size_bytes,
            expires_at: OffsetDateTime::now_utc(),
        }
    }

    fn rate_limit_json_resp() -> Response {
        (
            AxumStatus::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "0")],
            Json(ApiError {
                code: "rate_limited".into(),
                message: "Too many failed node authentication attempts".into(),
                hint: Some("Try again in 3 seconds.".into()),
                field: None,
            }),
        )
            .into_response()
    }

    #[derive(Clone)]
    struct MockR2UploadState {
        r2_origin: String,
        upload_id: Uuid,
        part_size: u64,
        parts_received: Arc<Mutex<BTreeMap<u32, Vec<u8>>>>,
        saw_auth_on_r2: Arc<AtomicUsize>,
        fail_part2_once_403: Arc<AtomicUsize>,
        completed: Arc<Mutex<Option<CompleteUploadRequest>>>,
    }

    #[tokio::test]
    async fn presigned_multipart_uploads_uniform_parts_resigns_403_and_captures_etags() {
        let r2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r2_origin = format!("http://{}", r2_listener.local_addr().unwrap());

        let st = MockR2UploadState {
            r2_origin: r2_origin.clone(),
            upload_id: Uuid::new_v4(),
            part_size: 16 * 1024,
            parts_received: Arc::new(Mutex::new(BTreeMap::new())),
            saw_auth_on_r2: Arc::new(AtomicUsize::new(0)),
            fail_part2_once_403: Arc::new(AtomicUsize::new(1)),
            completed: Arc::new(Mutex::new(None)),
        };

        let _r2 = MockServer {
            base: r2_origin.clone(),
            handle: tokio::spawn({
                let app = Router::new()
                    .route(
                        "/upload/{id}/part/{part}",
                        put(
                            |State(st): State<MockR2UploadState>,
                             AxumPath((_, part)): AxumPath<(Uuid, u32)>,
                             headers: HeaderMap,
                             body: Bytes| async move {
                                if headers.contains_key(header::AUTHORIZATION) {
                                    st.saw_auth_on_r2.fetch_add(1, Ordering::SeqCst);
                                }
                                if part == 2
                                    && st.fail_part2_once_403.swap(0, Ordering::SeqCst) == 1
                                {
                                    return AxumStatus::FORBIDDEN.into_response();
                                }
                                let etag = format!("\"etag-part-{part}-{}\"", body.len());
                                st.parts_received
                                    .lock()
                                    .unwrap()
                                    .insert(part, body.to_vec());
                                (AxumStatus::OK, [(header::ETAG, etag)]).into_response()
                            },
                        ),
                    )
                    .with_state(st.clone());
                async move {
                    let _ = axum::serve(r2_listener, app).await;
                }
            }),
        };

        let ctrl =
            spawn_mock_server(
                Router::new()
                    .route(
                        "/api/node/artifacts/uploads",
                        post(
                            |State(st): State<MockR2UploadState>,
                             headers: HeaderMap,
                             Json(_): Json<StartUploadRequest>| async move {
                                assert_eq!(
                                    headers.get(header::AUTHORIZATION).unwrap(),
                                    "Bearer labnode_upload_tok"
                                );
                                Json(start_resp(
                                    st.upload_id,
                                    UploadMode::PresignedMultipart,
                                    st.part_size,
                                ))
                            },
                        ),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}/parts",
                        post(
                            |State(st): State<MockR2UploadState>,
                             Json(req): Json<SignPartsRequest>| async move {
                                let parts = req
                                    .part_numbers
                                    .into_iter()
                                    .map(|n| SignedPartUrl {
                                        part_number: n,
                                        url: format!(
                                            "{}/upload/{}/part/{n}",
                                            st.r2_origin, st.upload_id
                                        ),
                                        expires_at: OffsetDateTime::now_utc(),
                                    })
                                    .collect();
                                Json(SignPartsResponse { parts })
                            },
                        ),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}/complete",
                        post(
                            |State(st): State<MockR2UploadState>,
                             Json(req): Json<CompleteUploadRequest>| async move {
                                *st.completed.lock().unwrap() = Some(req);
                                AxumStatus::OK
                            },
                        ),
                    )
                    .with_state(st.clone()),
            )
            .await;

        let payload: Vec<u8> = (0..40 * 1024).map(|i| (i % 253) as u8).collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let (_tmp, file_path) = write_tmp_file("golden.qcow2", &payload);

        let clients = fast_clients(&ctrl.base, "labnode_upload_tok", Some(&r2_origin), 3);
        let mut spec = UploadSpec::new(
            &file_path,
            UploadPurpose::Golden,
            Uuid::new_v4(),
            1024 * 1024,
        );
        spec.parts_batch_size = 2;

        let res = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.sha256, expected_sha);
        assert_eq!(res.size_bytes, payload.len() as u64);
        assert_eq!(st.saw_auth_on_r2.load(Ordering::SeqCst), 0);

        let parts = st.parts_received.lock().unwrap();
        assert_eq!(
            (
                parts.len(),
                parts[&1].len(),
                parts[&2].len(),
                parts[&3].len()
            ),
            (3, 16 * 1024, 16 * 1024, 8 * 1024)
        );
        let reassembled: Vec<u8> = parts.values().flatten().copied().collect();
        assert_eq!(reassembled, payload);

        let done = st.completed.lock().unwrap().clone().unwrap();
        assert_eq!(done.sha256, expected_sha);
        assert_eq!(
            done.parts.iter().map(|p| p.part_number).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[derive(Clone)]
    struct MockChunkedState {
        upload_id: Uuid,
        chunk_size: u64,
        buf: Arc<Mutex<Vec<u8>>>,
        fail_second_chunk_once: Arc<AtomicUsize>,
        head_hits: Arc<AtomicUsize>,
        completed: Arc<Mutex<Option<CompleteUploadRequest>>>,
    }

    #[derive(Deserialize)]
    struct OffsetQuery {
        offset: u64,
    }

    #[tokio::test]
    async fn localfs_chunked_upload_resumes_via_head_after_disconnect() {
        let st = MockChunkedState {
            upload_id: Uuid::new_v4(),
            chunk_size: 12 * 1024,
            buf: Arc::new(Mutex::new(Vec::new())),
            fail_second_chunk_once: Arc::new(AtomicUsize::new(1)),
            head_hits: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(Mutex::new(None)),
        };

        let srv =
            spawn_mock_server(
                Router::new()
                    .route(
                        "/api/node/artifacts/uploads",
                        post(
                            |State(st): State<MockChunkedState>,
                             Json(_): Json<StartUploadRequest>| async move {
                                Json(start_resp(st.upload_id, UploadMode::Chunked, st.chunk_size))
                            },
                        ),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}",
                        head(|State(st): State<MockChunkedState>| async move {
                            st.head_hits.fetch_add(1, Ordering::SeqCst);
                            let written = st.buf.lock().unwrap().len();
                            (AxumStatus::OK, [("Upload-Offset", written.to_string())])
                                .into_response()
                        })
                        .patch(
                            |State(st): State<MockChunkedState>,
                             Query(q): Query<OffsetQuery>,
                             headers: HeaderMap,
                             body: Bytes| async move {
                                assert_eq!(
                                    headers
                                        .get("X-Chunk-Sha256")
                                        .and_then(|v| v.to_str().ok())
                                        .unwrap(),
                                    hex::encode(Sha256::digest(&body))
                                );
                                if q.offset > 0
                                    && st.fail_second_chunk_once.swap(0, Ordering::SeqCst) == 1
                                {
                                    return AxumStatus::SERVICE_UNAVAILABLE.into_response();
                                }
                                let mut buf = st.buf.lock().unwrap();
                                if q.offset as usize != buf.len() {
                                    return AxumStatus::CONFLICT.into_response();
                                }
                                buf.extend_from_slice(&body);
                                AxumStatus::NO_CONTENT.into_response()
                            },
                        ),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}/complete",
                        post(
                            |State(st): State<MockChunkedState>,
                             Json(req): Json<CompleteUploadRequest>| async move {
                                *st.completed.lock().unwrap() = Some(req);
                                AxumStatus::OK
                            },
                        ),
                    )
                    .with_state(st.clone()),
            )
            .await;

        let payload: Vec<u8> = (0..30 * 1024).map(|i| ((i * 7) % 256) as u8).collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let (_tmp, file_path) = write_tmp_file("archive.tar", &payload);

        let clients = fast_clients(&srv.base, "labnode_chunk_tok", None, 3);
        let spec = UploadSpec::new(
            &file_path,
            UploadPurpose::Archive,
            Uuid::new_v4(),
            1024 * 1024,
        );
        let res = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(res.sha256, expected_sha);
        assert_eq!(*st.buf.lock().unwrap(), payload);
        assert_eq!(st.head_hits.load(Ordering::SeqCst), 1);
        let done = st.completed.lock().unwrap().clone().unwrap();
        assert_eq!(done.sha256, expected_sha);
        assert!(done.parts.is_empty());
    }

    #[tokio::test]
    async fn presigned_multipart_rejects_unpinned_part_url_and_respects_cancel() {
        let upload_id = Uuid::new_v4();
        let ctrl = spawn_mock_server(
            Router::new()
                .route(
                    "/api/node/artifacts/uploads",
                    post(move || async move {
                        Json(start_resp(upload_id, UploadMode::PresignedMultipart, 1024))
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/parts",
                    post(|| async {
                        Json(SignPartsResponse {
                            parts: vec![SignedPartUrl {
                                part_number: 1,
                                url: "https://evil.example.com/steal".into(),
                                expires_at: OffsetDateTime::now_utc(),
                            }],
                        })
                    }),
                ),
        )
        .await;

        let (_tmp, file) = write_tmp_file("disk.qcow2", &vec![1u8; 512]);
        let mut cfg = ArtifactClientConfig::new(&ctrl.base, "tok");
        cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
        let clients = ArtifactHttpClients::new(cfg).unwrap();

        let spec = UploadSpec::new(&file, UploadPurpose::Golden, Uuid::new_v4(), 4096);
        let err = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "forbidden");

        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = upload_artifact(&clients, &spec, &TransferObserver::noop(), &cancel)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
    }

    #[tokio::test]
    async fn localfs_chunked_upload_exhausts_retries_when_head_offset_does_not_advance() {
        let upload_id = Uuid::new_v4();
        let (patch_hits, head_hits) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));

        let srv =
            spawn_mock_server(
                Router::new()
                    .route(
                        "/api/node/artifacts/uploads",
                        post(move || async move {
                            Json(start_resp(upload_id, UploadMode::Chunked, 1024))
                        }),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}",
                        head({
                            let h = head_hits.clone();
                            move || {
                                let h = h.clone();
                                async move {
                                    h.fetch_add(1, Ordering::SeqCst);
                                    (AxumStatus::OK, [("Upload-Offset", "0")]).into_response()
                                }
                            }
                        })
                        .patch({
                            let p = patch_hits.clone();
                            move || {
                                let p = p.clone();
                                async move {
                                    p.fetch_add(1, Ordering::SeqCst);
                                    AxumStatus::INTERNAL_SERVER_ERROR.into_response()
                                }
                            }
                        }),
                    ),
            )
            .await;

        let (_tmp, file) = write_tmp_file("stuck.tar", &vec![9u8; 2048]);
        let clients = fast_clients(&srv.base, "tok", None, 3);
        let spec = UploadSpec::new(&file, UploadPurpose::Archive, Uuid::new_v4(), 4096);
        let err = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("after retries"), "{err}");
        assert_eq!(patch_hits.load(Ordering::SeqCst), 4);
        assert_eq!(head_hits.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn format_controller_error_parses_api_error_json_and_truncates_plain_fallback() {
        let cases = [
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"code":"rate_limited","message":"Too many failed node authentication attempts","hint":"Try again in 3 seconds."}"#,
                "Controller rejected upload start (429 Too Many Requests): Too many failed node authentication attempts",
                Some("Try again in 3 seconds."),
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"code":"forbidden","message":"Upload grant expired","hint":null}"#,
                "Controller rejected upload start (403 Forbidden): Upload grant expired",
                None,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "   ",
                "Controller rejected upload start (503 Service Unavailable)",
                None,
            ),
        ];
        for (status, body, expected_msg, expected_hint) in cases {
            let LabError::Backend { message, hint } =
                format_controller_error("Controller rejected upload start", status, body)
            else {
                panic!("expected Backend error");
            };
            assert_eq!(message, expected_msg);
            assert!(!message.contains('{'));
            assert_eq!(hint.as_deref(), expected_hint);
        }

        let long_body = format!("<html>\n{}\n</html>", "é".repeat(200));
        let LabError::Backend { message, hint } = format_controller_error(
            "Controller rejected upload start",
            StatusCode::BAD_GATEWAY,
            &long_body,
        ) else {
            panic!("expected Backend error");
        };
        assert!(message.starts_with("Controller rejected upload start (502 Bad Gateway): "));
        assert!(message.ends_with("...") && message.len() < 350 && hint.is_none());
    }

    #[test]
    fn effective_retry_delay_takes_max_of_backoff_and_retry_after() {
        assert_eq!(
            effective_retry_delay(Duration::from_millis(250), Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
        assert_eq!(
            effective_retry_delay(Duration::from_secs(5), Some(Duration::from_secs(1))),
            Duration::from_secs(5)
        );
        assert_eq!(
            effective_retry_delay(Duration::from_millis(400), None),
            Duration::from_millis(400)
        );
    }

    #[tokio::test]
    async fn control_plane_upload_steps_retry_429_and_503_then_succeed() {
        let upload_id = Uuid::new_v4();
        let (start_hits, parts_hits, complete_hits) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );

        let r2_server = spawn_mock_server(Router::new().route(
            "/upload/{id}/part/{part}",
            put(|AxumPath((_, part)): AxumPath<(Uuid, u32)>| async move {
                (AxumStatus::OK, [(header::ETAG, format!("\"etag-{part}\""))]).into_response()
            }),
        ))
        .await;
        let r2_origin = r2_server.base.clone();

        let ctrl_server = spawn_mock_server(
            Router::new()
                .route(
                    "/api/node/artifacts/uploads",
                    post({
                        let sh = start_hits.clone();
                        move || {
                            let sh = sh.clone();
                            async move {
                                match sh.fetch_add(1, Ordering::SeqCst) {
                                    0 => rate_limit_json_resp(),
                                    1 => AxumStatus::SERVICE_UNAVAILABLE.into_response(),
                                    _ => Json(start_resp(
                                        upload_id,
                                        UploadMode::PresignedMultipart,
                                        1024,
                                    ))
                                    .into_response(),
                                }
                            }
                        }
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/parts",
                    post({
                        let (ph, origin) = (parts_hits.clone(), r2_origin.clone());
                        move |Json(req): Json<SignPartsRequest>| {
                            let (ph, origin) = (ph.clone(), origin.clone());
                            async move {
                                if ph.fetch_add(1, Ordering::SeqCst) == 0 {
                                    return (
                                        AxumStatus::TOO_MANY_REQUESTS,
                                        [(header::RETRY_AFTER, "0")],
                                        "rate limited",
                                    )
                                        .into_response();
                                }
                                let parts = req
                                    .part_numbers
                                    .into_iter()
                                    .map(|p| SignedPartUrl {
                                        part_number: p,
                                        url: format!("{origin}/upload/{upload_id}/part/{p}"),
                                        expires_at: OffsetDateTime::now_utc(),
                                    })
                                    .collect();
                                Json(SignPartsResponse { parts }).into_response()
                            }
                        }
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/complete",
                    post({
                        let ch = complete_hits.clone();
                        move || {
                            let ch = ch.clone();
                            async move {
                                match ch.fetch_add(1, Ordering::SeqCst) {
                                    0 => (
                                        AxumStatus::TOO_MANY_REQUESTS,
                                        [(header::RETRY_AFTER, "0")],
                                    )
                                        .into_response(),
                                    1 => AxumStatus::BAD_GATEWAY.into_response(),
                                    _ => AxumStatus::OK.into_response(),
                                }
                            }
                        }
                    }),
                ),
        )
        .await;

        let (_tmp, file) = write_tmp_file("win11.qcow2", &vec![42u8; 1500]);
        let clients = fast_clients(&ctrl_server.base, "labnode_tok", Some(&r2_origin), 4);
        let spec = UploadSpec::new(&file, UploadPurpose::Golden, Uuid::new_v4(), 4096);
        let res = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(res.upload_id, upload_id.to_string());
        assert_eq!(
            (
                start_hits.load(Ordering::SeqCst),
                parts_hits.load(Ordering::SeqCst),
                complete_hits.load(Ordering::SeqCst),
            ),
            (3, 2, 3)
        );
    }

    #[tokio::test]
    async fn start_upload_formats_api_error_cleanly_when_retries_exhaust_or_4xx() {
        let hits = Arc::new(AtomicUsize::new(0));
        let ctrl_server = spawn_mock_server(Router::new().route(
            "/api/node/artifacts/uploads",
            post({
                let h = hits.clone();
                move || {
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        rate_limit_json_resp()
                    }
                }
            }),
        ))
        .await;

        let (_tmp, file) = write_tmp_file("disk.qcow2", b"hello");
        let clients = fast_clients(&ctrl_server.base, "tok", None, 2);
        let spec = UploadSpec::new(&file, UploadPurpose::Golden, Uuid::new_v4(), 4096);
        let err = upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let LabError::Backend { message, hint } = err else {
            panic!("expected Backend error, got {err:?}");
        };
        assert_eq!(
            message,
            "Controller rejected upload start (429 Too Many Requests): Too many failed node authentication attempts"
        );
        assert!(!message.contains('{'));
        assert_eq!(hint.as_deref(), Some("Try again in 3 seconds."));
    }

    #[tokio::test]
    async fn upload_chunked_skips_head_probe_on_429() {
        let upload_id = Uuid::new_v4();
        let (patch_hits, head_hits) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));

        let ctrl_server =
            spawn_mock_server(
                Router::new()
                    .route(
                        "/api/node/artifacts/uploads",
                        post(move || async move {
                            Json(start_resp(upload_id, UploadMode::Chunked, 1024))
                        }),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}",
                        head({
                            let hh = head_hits.clone();
                            move || {
                                let hh = hh.clone();
                                async move {
                                    hh.fetch_add(1, Ordering::SeqCst);
                                    (AxumStatus::OK, [("Upload-Offset", "0")]).into_response()
                                }
                            }
                        })
                        .patch({
                            let (ph, b) = (patch_hits.clone(), buf.clone());
                            move |body: Bytes| {
                                let (ph, b) = (ph.clone(), b.clone());
                                async move {
                                    if ph.fetch_add(1, Ordering::SeqCst) == 0 {
                                        return (
                                            AxumStatus::TOO_MANY_REQUESTS,
                                            [(header::RETRY_AFTER, "0")],
                                            "rate limited",
                                        )
                                            .into_response();
                                    }
                                    b.lock().unwrap().extend_from_slice(&body);
                                    AxumStatus::NO_CONTENT.into_response()
                                }
                            }
                        }),
                    )
                    .route(
                        "/api/node/artifacts/uploads/{id}/complete",
                        post(|| async { AxumStatus::OK }),
                    ),
            )
            .await;

        let payload = vec![7u8; 512];
        let (_tmp, file) = write_tmp_file("chunked.qcow2", &payload);
        let clients = fast_clients(&ctrl_server.base, "tok", None, 3);
        let spec = UploadSpec::new(&file, UploadPurpose::Golden, Uuid::new_v4(), 4096);
        upload_artifact(
            &clients,
            &spec,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(patch_hits.load(Ordering::SeqCst), 2);
        assert_eq!(head_hits.load(Ordering::SeqCst), 0);
        assert_eq!(*buf.lock().unwrap(), payload);
    }
}
