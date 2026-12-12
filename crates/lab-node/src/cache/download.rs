//! Resumable dual-client HTTP artifact downloads with `.part` Range resume, jittered retries,
//! full-object SHA-256 verification, and atomic promotion into the cache.

use std::fs::File;
use std::path::{Path, PathBuf};

use futures_util::StreamExt as _;
use lab_core::{LabError, LabResult};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, LOCATION, RANGE};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use super::http::ArtifactHttpClients;
use super::local::{normalize_sha256, part_path_for, set_unix_mode, sha256_file_blocking};
use super::{NodeArtifactCache, TransferObserver};

/// Hard safety cap on bytes written to disk when `expected_size == 0` (unknown size).
const MAX_UNKNOWN_SIZE_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024 * 1024;

impl NodeArtifactCache {
    /// Download an artifact from `endpoint_path` on `clients` into `dest_path` using the dual
    /// SSRF-hardened client boundary, `Range` resume via `.part`, `backon` jittered retries,
    /// full-object SHA-256 verification, optional `chmod 0444`, and atomic rename.
    #[expect(
        clippy::too_many_arguments,
        reason = "artifact downloader keeps HTTP client boundary, integrity metadata, destination path, progress observer, and cancellation explicit"
    )]
    pub async fn download_artifact_to_path(
        &self,
        clients: &ArtifactHttpClients,
        endpoint_path: &str,
        expected_sha256: &str,
        expected_size: u64,
        dest_path: &Path,
        chmod_readonly: bool,
        observer: &TransferObserver,
        cancel: &CancellationToken,
    ) -> LabResult<PathBuf> {
        let expected_hex = normalize_sha256(expected_sha256)?;
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| LabError::invalid("Download destination has no parent dir", None))?;
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't create cache directory {}: {e}", parent.display()),
                None,
            )
        })?;

        let part_path = part_path_for(dest_path);
        let mut backoff = clients.retry_backoff();

        loop {
            if cancel.is_cancelled() {
                return Err(LabError::backend("Artifact download cancelled", None));
            }

            match download_attempt(
                clients,
                endpoint_path,
                expected_size,
                &part_path,
                observer,
                cancel,
            )
            .await
            {
                Ok(()) => break,
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::Retryable(reason)) => {
                    let Some(delay) = backoff.next() else {
                        return Err(LabError::backend(
                            format!("Artifact download failed after retries: {reason}"),
                            Some("Check connectivity to the controller and artifact storage."),
                        ));
                    };
                    tracing::warn!(
                        endpoint = endpoint_path,
                        delay_ms = delay.as_millis(),
                        reason = %reason,
                        "transient artifact download failure; retrying with resume"
                    );
                    observer.log(format!("Download interrupted ({reason}); retrying..."));
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancel.cancelled() => {
                            return Err(LabError::backend("Artifact download cancelled", None));
                        }
                    }
                }
            }
        }

        // Verify full-file SHA-256 over the completed .part file before promoting into cache.
        let verify_part = part_path.clone();
        let verify_cancel = cancel.clone();
        let (actual_sha256, actual_size) =
            tokio::task::spawn_blocking(move || sha256_file_blocking(&verify_part, &verify_cancel))
                .await
                .map_err(|e| {
                    LabError::backend(format!("SHA-256 verification panicked: {e}"), None)
                })??;

        if expected_size > 0 && actual_size != expected_size {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(LabError::backend(
                format!(
                    "Downloaded artifact size mismatch (expected {expected_size} bytes, got {actual_size})"
                ),
                None,
            ));
        }

        if actual_sha256 != expected_hex {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(LabError::backend(
                format!(
                    "Downloaded artifact SHA-256 mismatch (expected {expected_hex}, got {actual_sha256})"
                ),
                Some("The transfer or stored object was corrupted; partial file was discarded."),
            ));
        }

        if chmod_readonly {
            set_unix_mode(&part_path, 0o444)?;
        }

        let sync_part = part_path.clone();
        let rename_dest = dest_path.to_path_buf();
        tokio::task::spawn_blocking(move || -> LabResult<()> {
            let f = File::open(&sync_part).map_err(|e| {
                LabError::backend(
                    format!("Couldn't open {} to fsync: {e}", sync_part.display()),
                    None,
                )
            })?;
            f.sync_all().map_err(|e| {
                LabError::backend(format!("Couldn't fsync {}: {e}", sync_part.display()), None)
            })?;
            drop(f);
            std::fs::rename(&sync_part, &rename_dest).map_err(|e| {
                LabError::backend(
                    format!(
                        "Couldn't promote {} to {}: {e}",
                        sync_part.display(),
                        rename_dest.display()
                    ),
                    None,
                )
            })
        })
        .await
        .map_err(|e| LabError::backend(format!("cache finalize task panicked: {e}"), None))??;

        observer.progress(1.0);
        Ok(dest_path.to_path_buf())
    }
}

enum AttemptError {
    Retryable(String),
    Fatal(LabError),
}

async fn download_attempt(
    clients: &ArtifactHttpClients,
    endpoint_path: &str,
    expected_size: u64,
    part_path: &Path,
    observer: &TransferObserver,
    cancel: &CancellationToken,
) -> Result<(), AttemptError> {
    let mut offset = match tokio::fs::metadata(part_path).await {
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    };
    if expected_size > 0 && offset > expected_size {
        let _ = tokio::fs::remove_file(part_path).await;
        offset = 0;
    }
    if expected_size > 0 && offset == expected_size {
        return Ok(());
    }

    // Step 1: Ask controller via control_client (with Bearer token, redirect::Policy::none()).
    let mut ctrl_req = clients.control_request(reqwest::Method::GET, endpoint_path);
    if offset > 0 {
        ctrl_req = ctrl_req.header(RANGE, format!("bytes={offset}-"));
    }

    let ctrl_resp = tokio::select! {
        res = ctrl_req.send() => res.map_err(|e| AttemptError::Retryable(format!("controller request error: {e}")))?,
        () = cancel.cancelled() => return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None))),
    };

    let status = ctrl_resp.status();
    let data_resp = if matches!(
        status,
        StatusCode::FOUND | StatusCode::SEE_OTHER | StatusCode::TEMPORARY_REDIRECT
    ) {
        // R2 / S3 presigned GET redirect path: validate Location against Welcome.artifact_storage_origin
        // and follow via zero-auth `object_client`.
        let location = ctrl_resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                AttemptError::Fatal(LabError::backend(
                    "Controller returned redirect without Location header",
                    None,
                ))
            })?;
        let mut obj_req = clients
            .object_request(reqwest::Method::GET, location)
            .map_err(AttemptError::Fatal)?;
        if offset > 0 {
            obj_req = obj_req.header(RANGE, format!("bytes={offset}-"));
        }
        let resp = tokio::select! {
            res = obj_req.send() => res.map_err(|e| AttemptError::Retryable(format!("object storage request error: {e}")))?,
            () = cancel.cancelled() => return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None))),
        };
        let obj_status = resp.status();
        if obj_status == StatusCode::FORBIDDEN {
            // Presigned URL likely expired mid-resume: retry so the next iteration asks
            // control_client for a fresh 15-min presigned URL.
            return Err(AttemptError::Retryable(
                "presigned object URL returned 403 Forbidden (expired); re-signing".into(),
            ));
        }
        if obj_status.is_redirection() {
            return Err(AttemptError::Fatal(LabError::forbidden(
                format!("Object storage returned unexpected redirect ({obj_status})"),
                None,
            )));
        }
        resp
    } else {
        ctrl_resp
    };

    let data_status = data_resp.status();
    if data_status == StatusCode::RANGE_NOT_SATISFIABLE {
        // Partial file no longer aligns with server object: reset and retry cleanly.
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(AttemptError::Retryable(
            "server returned 416 Range Not Satisfiable; resetting partial download".into(),
        ));
    }
    if data_status == StatusCode::TOO_MANY_REQUESTS || data_status.is_server_error() {
        return Err(AttemptError::Retryable(format!(
            "artifact server returned {data_status}"
        )));
    }
    if data_status != StatusCode::OK && data_status != StatusCode::PARTIAL_CONTENT {
        return Err(AttemptError::Fatal(LabError::backend(
            format!("Artifact download failed with HTTP {data_status}"),
            None,
        )));
    }

    let append = if data_status == StatusCode::PARTIAL_CONTENT {
        if offset == 0 {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AttemptError::Fatal(LabError::backend(
                "Server returned unexpected 206 Partial Content for full-object request",
                None,
            )));
        }
        // Require Content-Range on 206 Partial Content and verify it starts at our exact offset.
        let Some(cr) = data_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        else {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AttemptError::Fatal(LabError::backend(
                "Server returned 206 Partial Content without a Content-Range header",
                None,
            )));
        };
        let expected_prefix = format!("bytes {offset}-");
        if !cr.starts_with(&expected_prefix) {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AttemptError::Retryable(format!(
                "unexpected Content-Range '{cr}' for offset {offset}"
            )));
        }
        true
    } else {
        offset = 0;
        false
    };

    if expected_size > 0
        && data_resp
            .content_length()
            .is_some_and(|cl| offset.saturating_add(cl) > expected_size)
    {
        let _ = tokio::fs::remove_file(part_path).await;
        return Err(AttemptError::Fatal(LabError::backend(
            format!(
                "Artifact response Content-Length exceeds expected size ({expected_size} bytes)"
            ),
            None,
        )));
    }

    let total_expected = if expected_size > 0 {
        Some(expected_size)
    } else {
        data_resp
            .content_length()
            .map(|cl| offset.saturating_add(cl))
    };
    let max_write_bytes = if expected_size > 0 {
        expected_size
    } else {
        total_expected
            .unwrap_or(MAX_UNKNOWN_SIZE_DOWNLOAD_BYTES)
            .min(MAX_UNKNOWN_SIZE_DOWNLOAD_BYTES)
    };

    let mut file = if append {
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(part_path)
            .await
    } else {
        tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .await
    }
    .map_err(|e| {
        AttemptError::Fatal(LabError::backend(
            format!("Couldn't open {} for writing: {e}", part_path.display()),
            None,
        ))
    })?;

    let mut written = offset;
    let mut stream = data_resp.bytes_stream();
    let mut last_reported = written;

    while let Some(chunk_res) = tokio::select! {
        item = stream.next() => item,
        () = cancel.cancelled() => {
            let _ = file.flush().await;
            return Err(AttemptError::Fatal(LabError::backend("Artifact download cancelled", None)));
        }
    } {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let _ = file.flush().await;
                return Err(AttemptError::Retryable(format!("stream read error: {e}")));
            }
        };
        let next_written = written.saturating_add(chunk.len() as u64);
        if next_written > max_write_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(AttemptError::Fatal(LabError::backend(
                format!(
                    "Artifact download exceeded maximum allowed size ({max_write_bytes} bytes)"
                ),
                None,
            )));
        }
        file.write_all(&chunk).await.map_err(|e| {
            AttemptError::Fatal(LabError::backend(
                format!("Failed writing {}: {e}", part_path.display()),
                Some("Check free disk space on the worker node."),
            ))
        })?;
        written = next_written;
        if let Some(tot) = total_expected
            && tot > 0
            && (written.saturating_sub(last_reported) >= 256 * 1024 || written >= tot)
        {
            last_reported = written;
            observer.progress((written as f64 / tot as f64) as f32);
        }
    }

    file.flush().await.map_err(|e| {
        AttemptError::Fatal(LabError::backend(
            format!("Failed flushing {}: {e}", part_path.display()),
            None,
        ))
    })?;

    if expected_size > 0 && written < expected_size {
        return Err(AttemptError::Retryable(format!(
            "stream ended early at {written}/{expected_size} bytes"
        )));
    }

    Ok(())
}
