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
use std::time::Duration;

use bytes::Bytes;
use lab_core::node::{
    CompleteUploadRequest, CompletedPart, SignPartsRequest, SignPartsResponse, StartUploadRequest,
    StartUploadResponse, UploadMode, UploadPurpose,
};
use lab_core::{ApiError, LabError, LabResult};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cache::{
    ArtifactHttpClients, TransferObserver, normalize_sha256, parse_retry_after, sha256_file,
};
use lab_node_proto::protocol::{DEFAULT_ARTIFACT_CHUNK_BYTES, UploadedArtifact};

/// Default number of presigned `UploadPart` URLs requested per `POST .../parts` batch.
pub const DEFAULT_PARTS_BATCH_SIZE: usize = 16;
/// Maximum allowed upload part size (256 MiB) to prevent OOM allocations from bogus responses.
const MAX_UPLOAD_PART_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum bytes read from HTTP error response bodies.
const MAX_ERROR_BODY_BYTES: usize = 4096;
/// Maximum UTF-8 bytes kept when falling back to a raw non-JSON controller error body.
const MAX_FALLBACK_ERROR_SNIPPET_BYTES: usize = 256;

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

fn effective_retry_delay(backoff_delay: Duration, retry_after: Option<Duration>) -> Duration {
    retry_after.map_or(backoff_delay, |ra| backoff_delay.max(ra))
}

fn truncate_utf8_snippet(text: &str, max_bytes: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= max_bytes {
        return collapsed;
    }
    let mut end = max_bytes;
    while end > 0 && !collapsed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &collapsed[..end])
}

/// Format a non-2xx controller response into a clean [`LabError`], parsing structured
/// [`ApiError`] JSON when present so raw JSON never leaks into user-facing UI errors.
fn format_controller_error(action: &str, status: StatusCode, body: &str) -> LabError {
    let trimmed = body.trim();
    if let Ok(api) = serde_json::from_str::<ApiError>(trimmed) {
        let message = api.message.trim();
        if !message.is_empty() {
            let hint = api.hint.as_deref().map(str::trim).filter(|h| !h.is_empty());
            return LabError::backend(format!("{action} ({status}): {message}"), hint);
        }
    }
    if trimmed.is_empty() {
        return LabError::backend(format!("{action} ({status})"), None);
    }
    let snippet = truncate_utf8_snippet(trimmed, MAX_FALLBACK_ERROR_SNIPPET_BYTES);
    LabError::backend(format!("{action} ({status}): {snippet}"), None)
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
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                }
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
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
                }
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
    tokio::select! {
        () = tokio::time::sleep(delay) => {}
        () = cancel.cancelled() => return Err(LabError::backend("Artifact upload cancelled", None)),
    }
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

async fn read_bounded_error_body(
    mut resp: reqwest::Response,
    cancel: &CancellationToken,
) -> String {
    let mut out = Vec::new();
    loop {
        let next = tokio::select! {
            chunk = resp.chunk() => chunk,
            () = cancel.cancelled() => break,
        };
        match next {
            Ok(Some(bytes)) => {
                let room = MAX_ERROR_BODY_BYTES.saturating_sub(out.len());
                if room == 0 {
                    break;
                }
                let take = bytes.len().min(room);
                out.extend_from_slice(&bytes[..take]);
                if out.len() >= MAX_ERROR_BODY_BYTES {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
    if cancel.is_cancelled() {
        return Err(LabError::backend("Artifact upload cancelled", None));
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> LabResult<(Bytes, String)> {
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
        let sha = hex::encode(Sha256::digest(&buf));
        Ok((Bytes::from(buf), sha))
    })
    .await
    .map_err(|e| LabError::backend(format!("read/hash slice task panicked: {e}"), None))?
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Json;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{head, post, put};
    use lab_core::node::SignedPartUrl;
    use serde::Deserialize;
    use time::OffsetDateTime;
    use tokio::net::TcpListener;

    use super::*;
    use crate::cache::ArtifactClientConfig;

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

    async fn start_r2_upload(
        State(st): State<MockR2UploadState>,
        headers: HeaderMap,
        Json(_req): Json<StartUploadRequest>,
    ) -> Json<StartUploadResponse> {
        assert_eq!(
            headers.get(header::AUTHORIZATION).unwrap(),
            "Bearer labnode_upload_tok"
        );
        Json(StartUploadResponse {
            upload_id: st.upload_id,
            mode: UploadMode::PresignedMultipart,
            part_size_bytes: st.part_size,
            expires_at: OffsetDateTime::now_utc(),
        })
    }

    async fn sign_r2_parts(
        State(st): State<MockR2UploadState>,
        Json(req): Json<SignPartsRequest>,
    ) -> Json<SignPartsResponse> {
        let parts = req
            .part_numbers
            .into_iter()
            .map(|n| SignedPartUrl {
                part_number: n,
                url: format!("{}/upload/{}/part/{n}", st.r2_origin, st.upload_id),
                expires_at: OffsetDateTime::now_utc(),
            })
            .collect();
        Json(SignPartsResponse { parts })
    }

    async fn put_r2_part(
        State(st): State<MockR2UploadState>,
        AxumPath((_id, part_num)): AxumPath<(Uuid, u32)>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if headers.contains_key(header::AUTHORIZATION) {
            st.saw_auth_on_r2.fetch_add(1, Ordering::SeqCst);
        }
        if part_num == 2 && st.fail_part2_once_403.swap(0, Ordering::SeqCst) == 1 {
            return AxumStatus::FORBIDDEN.into_response();
        }
        let etag = format!("\"etag-part-{part_num}-{}\"", body.len());
        st.parts_received
            .lock()
            .unwrap()
            .insert(part_num, body.to_vec());
        (AxumStatus::OK, [(header::ETAG, etag)]).into_response()
    }

    async fn complete_r2_upload(
        State(st): State<MockR2UploadState>,
        Json(req): Json<CompleteUploadRequest>,
    ) -> AxumStatus {
        *st.completed.lock().unwrap() = Some(req);
        AxumStatus::OK
    }

    #[tokio::test]
    async fn presigned_multipart_uploads_uniform_parts_resigns_403_and_captures_etags() {
        let r2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r2_origin = format!("http://{}", r2_listener.local_addr().unwrap());

        let st = MockR2UploadState {
            r2_origin: r2_origin.clone(),
            upload_id: Uuid::new_v4(),
            part_size: 16 * 1024, // 16 KiB parts for fast unit test
            parts_received: Arc::new(Mutex::new(BTreeMap::new())),
            saw_auth_on_r2: Arc::new(AtomicUsize::new(0)),
            fail_part2_once_403: Arc::new(AtomicUsize::new(1)),
            completed: Arc::new(Mutex::new(None)),
        };

        let r2_app = Router::new()
            .route("/upload/{id}/part/{part}", put(put_r2_part))
            .with_state(st.clone());
        tokio::spawn(async move {
            axum::serve(r2_listener, r2_app).await.unwrap();
        });

        let ctrl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_base = format!("http://{}", ctrl_listener.local_addr().unwrap());
        let ctrl_app = Router::new()
            .route("/api/node/artifacts/uploads", post(start_r2_upload))
            .route(
                "/api/node/artifacts/uploads/{id}/parts",
                post(sign_r2_parts),
            )
            .route(
                "/api/node/artifacts/uploads/{id}/complete",
                post(complete_r2_upload),
            )
            .with_state(st.clone());
        tokio::spawn(async move {
            axum::serve(ctrl_listener, ctrl_app).await.unwrap();
        });

        // 40 KiB payload -> parts 1 (16 KiB), 2 (16 KiB), 3 (8 KiB).
        let payload: Vec<u8> = (0..40 * 1024).map(|i| (i % 253) as u8).collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("golden.qcow2");
        std::fs::write(&file_path, &payload).unwrap();

        let mut cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_upload_tok");
        cfg.welcome_storage_origin = Some(r2_origin.clone());
        cfg.allow_storage_origin = Some(r2_origin);
        cfg.retry_min_delay = Duration::from_millis(5);
        cfg.retry_max_delay = Duration::from_millis(10);
        let clients = ArtifactHttpClients::new(cfg).unwrap();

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
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[&1].len(), 16 * 1024);
        assert_eq!(parts[&2].len(), 16 * 1024);
        assert_eq!(parts[&3].len(), 8 * 1024);
        let mut reassembled = Vec::new();
        for p in parts.values() {
            reassembled.extend_from_slice(p);
        }
        assert_eq!(reassembled, payload);

        let done = st.completed.lock().unwrap().clone().unwrap();
        assert_eq!(done.sha256, expected_sha);
        assert_eq!(done.parts.len(), 3);
        assert_eq!(done.parts[0].part_number, 1);
        assert_eq!(done.parts[1].part_number, 2);
        assert_eq!(done.parts[2].part_number, 3);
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

    async fn start_chunked(
        State(st): State<MockChunkedState>,
        Json(_req): Json<StartUploadRequest>,
    ) -> Json<StartUploadResponse> {
        Json(StartUploadResponse {
            upload_id: st.upload_id,
            mode: UploadMode::Chunked,
            part_size_bytes: st.chunk_size,
            expires_at: OffsetDateTime::now_utc(),
        })
    }

    async fn head_chunked(State(st): State<MockChunkedState>) -> Response {
        st.head_hits.fetch_add(1, Ordering::SeqCst);
        let written = st.buf.lock().unwrap().len();
        (AxumStatus::OK, [("Upload-Offset", written.to_string())]).into_response()
    }

    async fn patch_chunked(
        State(st): State<MockChunkedState>,
        Query(q): Query<OffsetQuery>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let expected_sha = hex::encode(Sha256::digest(&body));
        let got_sha = headers
            .get("X-Chunk-Sha256")
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(got_sha, expected_sha);

        if q.offset > 0 && st.fail_second_chunk_once.swap(0, Ordering::SeqCst) == 1 {
            // Simulate transient server disconnect/503 right after chunk 1 committed.
            return AxumStatus::SERVICE_UNAVAILABLE.into_response();
        }

        let mut buf = st.buf.lock().unwrap();
        if q.offset as usize != buf.len() {
            return AxumStatus::CONFLICT.into_response();
        }
        buf.extend_from_slice(&body);
        AxumStatus::NO_CONTENT.into_response()
    }

    async fn complete_chunked(
        State(st): State<MockChunkedState>,
        Json(req): Json<CompleteUploadRequest>,
    ) -> AxumStatus {
        *st.completed.lock().unwrap() = Some(req);
        AxumStatus::OK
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

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/api/node/artifacts/uploads", post(start_chunked))
            .route(
                "/api/node/artifacts/uploads/{id}",
                head(head_chunked).patch(patch_chunked),
            )
            .route(
                "/api/node/artifacts/uploads/{id}/complete",
                post(complete_chunked),
            )
            .with_state(st.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let payload: Vec<u8> = (0..30 * 1024).map(|i| ((i * 7) % 256) as u8).collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("archive.tar");
        std::fs::write(&file_path, &payload).unwrap();

        let mut cfg = ArtifactClientConfig::new(&base, "labnode_chunk_tok");
        cfg.retry_min_delay = Duration::from_millis(5);
        cfg.retry_max_delay = Duration::from_millis(10);
        let clients = ArtifactHttpClients::new(cfg).unwrap();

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
        let ctrl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_base = format!("http://{}", ctrl_listener.local_addr().unwrap());

        let app = Router::new()
            .route(
                "/api/node/artifacts/uploads",
                post(move || async move {
                    Json(StartUploadResponse {
                        upload_id,
                        mode: UploadMode::PresignedMultipart,
                        part_size_bytes: 1024,
                        expires_at: OffsetDateTime::now_utc(),
                    })
                }),
            )
            .route(
                "/api/node/artifacts/uploads/{id}/parts",
                post(|| async {
                    Json(SignPartsResponse {
                        parts: vec![SignedPartUrl {
                            part_number: 1,
                            // Compromised controller returns evil origin!
                            url: "https://evil.example.com/steal".into(),
                            expires_at: OffsetDateTime::now_utc(),
                        }],
                    })
                }),
            );
        tokio::spawn(async move {
            axum::serve(ctrl_listener, app).await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("disk.qcow2");
        std::fs::write(&file, vec![1u8; 512]).unwrap();

        let mut cfg = ArtifactClientConfig::new(&ctrl_base, "tok");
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

        // Pre-cancelled token aborts immediately.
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
        let patch_hits = Arc::new(AtomicUsize::new(0));
        let head_hits = Arc::new(AtomicUsize::new(0));

        let p_hits = patch_hits.clone();
        let h_hits = head_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/api/node/artifacts/uploads",
                post(move || async move {
                    Json(StartUploadResponse {
                        upload_id,
                        mode: UploadMode::Chunked,
                        part_size_bytes: 1024,
                        expires_at: OffsetDateTime::now_utc(),
                    })
                }),
            )
            .route(
                "/api/node/artifacts/uploads/{id}",
                head(move || {
                    let h = h_hits.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (AxumStatus::OK, [("Upload-Offset", "0")]).into_response()
                    }
                })
                .patch(move || {
                    let p = p_hits.clone();
                    async move {
                        p.fetch_add(1, Ordering::SeqCst);
                        AxumStatus::INTERNAL_SERVER_ERROR.into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("stuck.tar");
        std::fs::write(&file, vec![9u8; 2048]).unwrap();

        let mut cfg = ArtifactClientConfig::new(&base, "tok");
        cfg.max_retries = 3;
        cfg.retry_min_delay = Duration::from_millis(2);
        cfg.retry_max_delay = Duration::from_millis(5);
        let clients = ArtifactHttpClients::new(cfg).unwrap();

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
        // Initial attempt + 3 retries = 4 PATCH attempts, 3 HEAD resume queries.
        assert_eq!(patch_hits.load(Ordering::SeqCst), 4);
        assert_eq!(head_hits.load(Ordering::SeqCst), 3);
    }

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

    #[test]
    fn format_controller_error_parses_api_error_json_and_truncates_plain_fallback() {
        let json_body = r#"{"code":"rate_limited","message":"Too many failed node authentication attempts","hint":"Try again in 3 seconds."}"#;
        let err = format_controller_error(
            "Controller rejected upload start",
            StatusCode::TOO_MANY_REQUESTS,
            json_body,
        );
        match err {
            LabError::Backend { message, hint } => {
                assert_eq!(
                    message,
                    "Controller rejected upload start (429 Too Many Requests): Too many failed node authentication attempts"
                );
                assert!(!message.contains('{'), "must not leak raw JSON: {message}");
                assert_eq!(hint.as_deref(), Some("Try again in 3 seconds."));
            }
            other => panic!("expected Backend error, got {other:?}"),
        }

        // ApiError without hint keeps hint = None.
        let no_hint = r#"{"code":"forbidden","message":"Upload grant expired","hint":null}"#;
        let err = format_controller_error(
            "Controller rejected upload start",
            StatusCode::FORBIDDEN,
            no_hint,
        );
        match err {
            LabError::Backend { message, hint } => {
                assert_eq!(
                    message,
                    "Controller rejected upload start (403 Forbidden): Upload grant expired"
                );
                assert!(hint.is_none());
            }
            other => panic!("expected Backend error, got {other:?}"),
        }

        // Non-JSON body is whitespace-collapsed and truncated cleanly on UTF-8 boundary.
        let long_body = format!("<html>\n{}\n</html>", "é".repeat(200));
        let err = format_controller_error(
            "Controller rejected upload start",
            StatusCode::BAD_GATEWAY,
            &long_body,
        );
        match err {
            LabError::Backend { message, hint } => {
                assert!(
                    message.starts_with("Controller rejected upload start (502 Bad Gateway): ")
                );
                assert!(message.ends_with("..."), "{message}");
                assert!(message.len() < 350, "snippet too long: {}", message.len());
                assert!(hint.is_none());
            }
            other => panic!("expected Backend error, got {other:?}"),
        }

        // Empty body omits trailing colon.
        let err = format_controller_error(
            "Controller rejected upload start",
            StatusCode::SERVICE_UNAVAILABLE,
            "   ",
        );
        match err {
            LabError::Backend { message, hint } => {
                assert_eq!(
                    message,
                    "Controller rejected upload start (503 Service Unavailable)"
                );
                assert!(hint.is_none());
            }
            other => panic!("expected Backend error, got {other:?}"),
        }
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
        let start_hits = Arc::new(AtomicUsize::new(0));
        let parts_hits = Arc::new(AtomicUsize::new(0));
        let complete_hits = Arc::new(AtomicUsize::new(0));

        let r2_server = spawn_mock_server(Router::new().route(
            "/upload/{id}/part/{part}",
            put(|AxumPath((_id, part)): AxumPath<(Uuid, u32)>| async move {
                (AxumStatus::OK, [(header::ETAG, format!("\"etag-{part}\""))]).into_response()
            }),
        ))
        .await;
        let r2_origin = r2_server.base.clone();

        let sh = start_hits.clone();
        let ph = parts_hits.clone();
        let ch = complete_hits.clone();
        let r2_for_parts = r2_origin.clone();
        let ctrl_server = spawn_mock_server(
            Router::new()
                .route(
                    "/api/node/artifacts/uploads",
                    post(move || {
                        let sh = sh.clone();
                        async move {
                            let n = sh.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                return (
                                    AxumStatus::TOO_MANY_REQUESTS,
                                    [(header::RETRY_AFTER, "0")],
                                    Json(ApiError {
                                        code: "rate_limited".into(),
                                        message: "Too many failed node authentication attempts"
                                            .into(),
                                        hint: Some("Try again in 3 seconds.".into()),
                                        field: None,
                                    }),
                                )
                                    .into_response();
                            }
                            if n == 1 {
                                return AxumStatus::SERVICE_UNAVAILABLE.into_response();
                            }
                            Json(StartUploadResponse {
                                upload_id,
                                mode: UploadMode::PresignedMultipart,
                                part_size_bytes: 1024,
                                expires_at: OffsetDateTime::now_utc(),
                            })
                            .into_response()
                        }
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/parts",
                    post(move |Json(req): Json<SignPartsRequest>| {
                        let ph = ph.clone();
                        let origin = r2_for_parts.clone();
                        async move {
                            let n = ph.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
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
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/complete",
                    post(move || {
                        let ch = ch.clone();
                        async move {
                            let n = ch.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                return (
                                    AxumStatus::TOO_MANY_REQUESTS,
                                    [(header::RETRY_AFTER, "0")],
                                )
                                    .into_response();
                            }
                            if n == 1 {
                                return AxumStatus::BAD_GATEWAY.into_response();
                            }
                            AxumStatus::OK.into_response()
                        }
                    }),
                ),
        )
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("win11.qcow2");
        std::fs::write(&file, vec![42u8; 1500]).unwrap();

        let mut cfg = ArtifactClientConfig::new(&ctrl_server.base, "labnode_tok");
        cfg.welcome_storage_origin = Some(r2_origin.clone());
        cfg.allow_storage_origin = Some(r2_origin);
        cfg.max_retries = 4;
        cfg.retry_min_delay = Duration::from_millis(1);
        cfg.retry_max_delay = Duration::from_millis(2);
        let clients = ArtifactHttpClients::new(cfg).unwrap();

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
        assert_eq!(start_hits.load(Ordering::SeqCst), 3);
        assert_eq!(parts_hits.load(Ordering::SeqCst), 2);
        assert_eq!(complete_hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn start_upload_formats_api_error_cleanly_when_retries_exhaust_or_4xx() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let ctrl_server = spawn_mock_server(Router::new().route(
            "/api/node/artifacts/uploads",
            post(move || {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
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
                }
            }),
        ))
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("disk.qcow2");
        std::fs::write(&file, b"hello").unwrap();

        let mut cfg = ArtifactClientConfig::new(&ctrl_server.base, "tok");
        cfg.max_retries = 2;
        cfg.retry_min_delay = Duration::from_millis(1);
        cfg.retry_max_delay = Duration::from_millis(2);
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
        // 1 initial attempt + 2 retries = 3 hits.
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        match err {
            LabError::Backend { message, hint } => {
                assert_eq!(
                    message,
                    "Controller rejected upload start (429 Too Many Requests): Too many failed node authentication attempts"
                );
                assert!(!message.contains('{'));
                assert_eq!(hint.as_deref(), Some("Try again in 3 seconds."));
            }
            other => panic!("expected Backend error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn upload_chunked_skips_head_probe_on_429() {
        let upload_id = Uuid::new_v4();
        let patch_hits = Arc::new(AtomicUsize::new(0));
        let head_hits = Arc::new(AtomicUsize::new(0));
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));

        let ph = patch_hits.clone();
        let hh = head_hits.clone();
        let b = buf.clone();
        let ctrl_server = spawn_mock_server(
            Router::new()
                .route(
                    "/api/node/artifacts/uploads",
                    post(move || async move {
                        Json(StartUploadResponse {
                            upload_id,
                            mode: UploadMode::Chunked,
                            part_size_bytes: 1024,
                            expires_at: OffsetDateTime::now_utc(),
                        })
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}",
                    head(move || {
                        let hh = hh.clone();
                        async move {
                            hh.fetch_add(1, Ordering::SeqCst);
                            (AxumStatus::OK, [("Upload-Offset", "0")]).into_response()
                        }
                    })
                    .patch(move |body: Bytes| {
                        let ph = ph.clone();
                        let b = b.clone();
                        async move {
                            let n = ph.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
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
                    }),
                )
                .route(
                    "/api/node/artifacts/uploads/{id}/complete",
                    post(|| async { AxumStatus::OK }),
                ),
        )
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("chunked.qcow2");
        let payload = vec![7u8; 512];
        std::fs::write(&file, &payload).unwrap();

        let mut cfg = ArtifactClientConfig::new(&ctrl_server.base, "tok");
        cfg.max_retries = 3;
        cfg.retry_min_delay = Duration::from_millis(1);
        cfg.retry_max_delay = Duration::from_millis(2);
        let clients = ArtifactHttpClients::new(cfg).unwrap();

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
        assert_eq!(
            head_hits.load(Ordering::SeqCst),
            0,
            "429 on PATCH must not issue a redundant HEAD resume probe"
        );
        assert_eq!(*buf.lock().unwrap(), payload);
    }
}
