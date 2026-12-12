//! Resumable 64 MiB artifact uploader for `labctl` (ISOs via `/api/images/uploads/*` and software
//! pack artifacts via `/api/packs/uploads/*`), supporting both direct R2 `presigned_multipart`
//! uploads and `LocalFS` `chunked` `PATCH` uploads with `HEAD` resume and zero `object_store` dep.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::time::Duration;

use backon::{BackoffBuilder as _, ExponentialBuilder};
use bytes::Bytes;
use lab_core::{
    ApiError, CompleteUploadRequest, CompletedPart, SignPartsRequest, SignPartsResponse,
    StartUploadRequest, StartUploadResponse, UploadMode,
};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::client::{Client, ClientError, ClientResult};

const DEFAULT_PART_SIZE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PART_SIZE_BYTES: u64 = 128 * 1024 * 1024;
const PARTS_BATCH_SIZE: usize = 16;
const CHUNK_TIMEOUT: Duration = Duration::from_mins(10);
const COMPLETE_TIMEOUT: Duration = Duration::from_mins(10);

fn retry_backoff() -> backon::ExponentialBackoff {
    ExponentialBuilder::default()
        .with_min_delay(Duration::from_millis(200))
        .with_max_delay(Duration::from_secs(5))
        .with_max_times(5)
        .build()
}

/// Compute `(size_bytes, lowercase_hex_sha256)` streamingly without loading the file into RAM.
pub fn hash_local_file(path: &Path) -> ClientResult<(u64, String)> {
    let mut f = File::open(path).map_err(|e| {
        ClientError::local(
            format!("couldn't open {}: {e}", path.display()),
            Some("Check that the file exists and is readable."),
        )
    })?;
    let meta = f
        .metadata()
        .map_err(|e| ClientError::local(format!("couldn't stat {}: {e}", path.display()), None))?;
    if !meta.is_file() {
        return Err(ClientError::local(
            format!("{} is not a regular file", path.display()),
            None,
        ));
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| {
            ClientError::local(format!("couldn't read {}: {e}", path.display()), None)
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn read_slice(path: &Path, offset: u64, len: usize) -> ClientResult<Bytes> {
    let mut f = File::open(path)
        .map_err(|e| ClientError::local(format!("couldn't open {}: {e}", path.display()), None))?;
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| ClientError::local(format!("couldn't seek {}: {e}", path.display()), None))?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf)
        .map_err(|e| ClientError::local(format!("couldn't read {}: {e}", path.display()), None))?;
    Ok(Bytes::from(buf))
}

/// Upload `file_path` to `base_path` (`/api/images/uploads` or `/api/packs/uploads`) using
/// `labd`'s unified 64 MiB resumable upload protocol.
pub(crate) async fn upload_resumable<T: DeserializeOwned>(
    client: &Client,
    base_path: &str,
    file_path: &Path,
    mut start_req: StartUploadRequest,
) -> ClientResult<(T, Value)> {
    let path_owned = file_path.to_path_buf();
    let (size_bytes, sha256) = tokio::task::spawn_blocking(move || hash_local_file(&path_owned))
        .await
        .map_err(|e| ClientError::local(format!("hashing task failed: {e}"), None))??;

    if size_bytes == 0 {
        return Err(ClientError::local(
            format!("{} is empty", file_path.display()),
            Some("Provide a non-empty artifact file."),
        ));
    }

    start_req.size_bytes = size_bytes;
    start_req.sha256 = Some(sha256.clone());
    if start_req.file_name.is_none() {
        start_req.file_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
    }

    let start_body = serde_json::to_value(&start_req).map_err(|e| {
        ClientError::local(format!("couldn't encode upload start request: {e}"), None)
    })?;
    let (start_resp, _): (StartUploadResponse, Value) =
        client.post(base_path, Some(start_body)).await?;
    let part_size = if start_resp.part_size_bytes > 0 {
        start_resp.part_size_bytes.clamp(1, MAX_PART_SIZE_BYTES)
    } else {
        DEFAULT_PART_SIZE_BYTES
    };

    let completed_parts = match start_resp.mode {
        UploadMode::PresignedMultipart => {
            upload_presigned_multipart(
                client,
                base_path,
                file_path,
                start_resp.upload_id,
                size_bytes,
                part_size,
            )
            .await?
        }
        UploadMode::Chunked => {
            upload_chunked(
                client,
                base_path,
                file_path,
                start_resp.upload_id,
                size_bytes,
                part_size.min(DEFAULT_PART_SIZE_BYTES),
            )
            .await?;
            Vec::new()
        }
    };

    let complete_req = CompleteUploadRequest {
        sha256,
        parts: completed_parts,
    };
    let complete_body = serde_json::to_value(&complete_req).map_err(|e| {
        ClientError::local(
            format!("couldn't encode upload complete request: {e}"),
            None,
        )
    })?;
    let complete_path = format!("{base_path}/{}/complete", start_resp.upload_id);
    client
        .post_with_timeout(&complete_path, Some(complete_body), COMPLETE_TIMEOUT)
        .await
}

async fn upload_presigned_multipart(
    client: &Client,
    base_path: &str,
    file_path: &Path,
    upload_id: Uuid,
    size_bytes: u64,
    part_size: u64,
) -> ClientResult<Vec<CompletedPart>> {
    let object_http = client.object_http_client()?;
    let total_parts = u32::try_from(size_bytes.div_ceil(part_size))
        .map_err(|_| ClientError::local("file requires too many multipart upload parts", None))?;
    let mut completed = Vec::with_capacity(total_parts as usize);
    let mut next_part = 1u32;

    while next_part <= total_parts {
        let batch_end = next_part
            .saturating_add(PARTS_BATCH_SIZE as u32)
            .saturating_sub(1)
            .min(total_parts);
        let part_numbers: Vec<u32> = (next_part..=batch_end).collect();
        let mut urls = request_signed_parts(client, base_path, upload_id, &part_numbers).await?;

        for part_number in part_numbers {
            let offset = u64::from(part_number - 1).saturating_mul(part_size);
            let len = size_bytes.saturating_sub(offset).min(part_size) as usize;
            let p_owned = file_path.to_path_buf();
            let data = tokio::task::spawn_blocking(move || read_slice(&p_owned, offset, len))
                .await
                .map_err(|e| ClientError::local(format!("read slice failed: {e}"), None))??;

            let mut current_url = urls.remove(&part_number).ok_or_else(|| {
                ClientError::local(
                    format!("labd omitted presigned URL for part {part_number}"),
                    None,
                )
            })?;
            let etag = put_part_with_retry(
                client,
                &object_http,
                base_path,
                upload_id,
                part_number,
                &mut current_url,
                data,
            )
            .await?;
            completed.push(CompletedPart { part_number, etag });
        }

        next_part = batch_end.saturating_add(1);
    }

    Ok(completed)
}

async fn request_signed_parts(
    client: &Client,
    base_path: &str,
    upload_id: Uuid,
    part_numbers: &[u32],
) -> ClientResult<HashMap<u32, String>> {
    let req = SignPartsRequest {
        part_numbers: part_numbers.to_vec(),
    };
    let body = serde_json::to_value(&req)
        .map_err(|e| ClientError::local(format!("couldn't encode parts request: {e}"), None))?;
    let path = format!("{base_path}/{upload_id}/parts");
    let (resp, _): (SignPartsResponse, Value) = client.post(&path, Some(body)).await?;
    Ok(resp
        .parts
        .into_iter()
        .map(|p| (p.part_number, p.url))
        .collect())
}

async fn put_part_with_retry(
    client: &Client,
    object_http: &reqwest::Client,
    base_path: &str,
    upload_id: Uuid,
    part_number: u32,
    current_url: &mut String,
    data: Bytes,
) -> ClientResult<String> {
    let mut backoff = retry_backoff();
    loop {
        let resp = object_http
            .put(current_url.as_str())
            .timeout(CHUNK_TIMEOUT)
            .header(CONTENT_LENGTH, data.len())
            .body(data.clone())
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                let etag = r
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ClientError::local(
                            format!("object storage omitted ETag for part {part_number}"),
                            Some("Verify bucket CORS/storage configuration exposes ETag."),
                        )
                    })?;
                return Ok(etag.to_owned());
            }
            Ok(r) if r.status() == StatusCode::FORBIDDEN => {
                let Some(delay) = backoff.next() else {
                    return Err(ClientError::local(
                        format!("part {part_number} upload rejected with 403 after retries"),
                        None,
                    ));
                };
                tokio::time::sleep(delay).await;
                let mut refreshed =
                    request_signed_parts(client, base_path, upload_id, &[part_number]).await?;
                if let Some(url) = refreshed.remove(&part_number) {
                    *current_url = url;
                }
            }
            Ok(r)
                if r.status() == StatusCode::TOO_MANY_REQUESTS || r.status().is_server_error() =>
            {
                let status = r.status();
                let Some(delay) = backoff.next() else {
                    return Err(ClientError::local(
                        format!("part {part_number} upload failed with HTTP {status}"),
                        None,
                    ));
                };
                tokio::time::sleep(delay).await;
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                return Err(ClientError::local(
                    format!(
                        "part {part_number} upload rejected ({status}): {}",
                        body.trim()
                    ),
                    None,
                ));
            }
            Err(e) => {
                let Some(delay) = backoff.next() else {
                    return Err(ClientError::local(
                        format!("part {part_number} upload network error: {e}"),
                        None,
                    ));
                };
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn upload_chunked(
    client: &Client,
    base_path: &str,
    file_path: &Path,
    upload_id: Uuid,
    size_bytes: u64,
    chunk_size: u64,
) -> ClientResult<()> {
    let chunk_size = chunk_size.clamp(1, DEFAULT_PART_SIZE_BYTES);
    let mut offset = 0u64;
    let mut backoff = retry_backoff();

    while offset < size_bytes {
        let len = size_bytes.saturating_sub(offset).min(chunk_size) as usize;
        let p_owned = file_path.to_path_buf();
        let chunk = tokio::task::spawn_blocking(move || read_slice(&p_owned, offset, len))
            .await
            .map_err(|e| ClientError::local(format!("read chunk failed: {e}"), None))??;
        let chunk_sha = hex::encode(Sha256::digest(&chunk));

        loop {
            let patch_path = format!("{base_path}/{upload_id}?offset={offset}");
            let res = client
                .raw_request(reqwest::Method::PATCH, &patch_path)
                .timeout(CHUNK_TIMEOUT)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, chunk.len())
                .header("X-Chunk-Sha256", &chunk_sha)
                .body(chunk.clone())
                .send()
                .await;

            match res {
                Ok(r) if r.status().is_success() => {
                    offset = offset.saturating_add(len as u64);
                    backoff = retry_backoff();
                    break;
                }
                Ok(r)
                    if r.status() == StatusCode::CONFLICT
                        || r.status() == StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    let status = r.status();
                    let Some(delay) = backoff.next() else {
                        return Err(ClientError::local(
                            format!("chunk upload at offset {offset} failed ({status})"),
                            None,
                        ));
                    };
                    tokio::time::sleep(delay).await;
                    if let Ok(server_offset) =
                        query_resume_offset(client, base_path, upload_id).await
                    {
                        let next_offset = server_offset.min(size_bytes);
                        if next_offset > offset {
                            offset = next_offset;
                            backoff = retry_backoff();
                            break;
                        }
                        if next_offset != offset {
                            offset = next_offset;
                            break;
                        }
                    }
                }
                Ok(r) => {
                    let status = r.status();
                    let bytes = r.bytes().await.unwrap_or_default();
                    let error =
                        serde_json::from_slice::<ApiError>(&bytes).unwrap_or_else(|_| ApiError {
                            code: format!("http_{}", status.as_u16()),
                            message: format!("labd rejected upload chunk with HTTP {status}"),
                            hint: None,
                            field: None,
                        });
                    return Err(ClientError::Api {
                        status: status.as_u16(),
                        error,
                    });
                }
                Err(e) => {
                    let Some(delay) = backoff.next() else {
                        return Err(ClientError::Unreachable {
                            url: client.base_url().to_owned(),
                            detail: format!("chunk upload failed at offset {offset}: {e}"),
                        });
                    };
                    tokio::time::sleep(delay).await;
                    if let Ok(server_offset) =
                        query_resume_offset(client, base_path, upload_id).await
                    {
                        let next_offset = server_offset.min(size_bytes);
                        if next_offset > offset {
                            offset = next_offset;
                            backoff = retry_backoff();
                            break;
                        }
                        if next_offset != offset {
                            offset = next_offset;
                            break;
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

async fn query_resume_offset(
    client: &Client,
    base_path: &str,
    upload_id: Uuid,
) -> ClientResult<u64> {
    let path = format!("{base_path}/{upload_id}");
    let resp = client
        .raw_request(reqwest::Method::HEAD, &path)
        .send()
        .await
        .map_err(|e| ClientError::Unreachable {
            url: client.base_url().to_owned(),
            detail: format!("HEAD resume check failed: {e}"),
        })?;
    if !resp.status().is_success() {
        return Err(ClientError::local(
            format!("HEAD resume check returned HTTP {}", resp.status()),
            None,
        ));
    }
    resp.headers()
        .get("upload-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or_else(|| ClientError::local("labd omitted Upload-Offset header", None))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{patch, post, put};
    use axum::{Json, Router};
    use lab_core::{SignedPartUrl, UploadPurpose};
    use tokio::sync::Mutex;

    use super::*;
    use crate::client::ClientAuth;

    #[derive(Clone)]
    struct MockR2State {
        base_url: String,
        upload_id: Uuid,
        part_size: u64,
        parts: Arc<Mutex<HashMap<u32, Vec<u8>>>>,
        part2_attempts: Arc<AtomicUsize>,
        leaked_auth: Arc<AtomicUsize>,
        completed: Arc<Mutex<Option<CompleteUploadRequest>>>,
    }

    #[tokio::test]
    async fn presigned_multipart_uploads_without_auth_leak_and_retries_403_resign() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = MockR2State {
            base_url: base_url.clone(),
            upload_id: Uuid::new_v4(),
            part_size: 4096,
            parts: Arc::new(Mutex::new(HashMap::new())),
            part2_attempts: Arc::new(AtomicUsize::new(0)),
            leaked_auth: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(Mutex::new(None)),
        };

        let app = Router::new()
            .route(
                "/api/images/uploads",
                post(|State(st): State<MockR2State>, Json(_req): Json<StartUploadRequest>| async move {
                    (
                        StatusCode::CREATED,
                        Json(StartUploadResponse {
                            upload_id: st.upload_id,
                            mode: UploadMode::PresignedMultipart,
                            part_size_bytes: st.part_size,
                            expires_at: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
                        }),
                    )
                }),
            )
            .route(
                "/api/images/uploads/{id}/parts",
                post(
                    |State(st): State<MockR2State>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(req): Json<SignPartsRequest>| async move {
                        assert_eq!(id, st.upload_id);
                        let gen_num = st.part2_attempts.load(Ordering::SeqCst);
                        let parts = req
                            .part_numbers
                            .into_iter()
                            .map(|n| SignedPartUrl {
                                part_number: n,
                                url: format!("{}/r2-object/part/{n}?gen={gen_num}", st.base_url),
                                expires_at: time::OffsetDateTime::now_utc()
                                    + time::Duration::minutes(15),
                            })
                            .collect();
                        Json(SignPartsResponse { parts })
                    },
                ),
            )
            .route(
                "/r2-object/part/{num}",
                put(
                    |State(st): State<MockR2State>,
                     AxumPath(num): AxumPath<u32>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        if headers.contains_key("authorization")
                            || headers.contains_key("cf-access-client-id")
                            || headers.contains_key("cf-access-client-secret")
                        {
                            st.leaked_auth.fetch_add(1, Ordering::SeqCst);
                        }
                        if num == 2 && st.part2_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        st.parts.lock().await.insert(num, body.to_vec());
                        let mut resp = StatusCode::OK.into_response();
                        resp.headers_mut().insert(
                            ETAG,
                            HeaderValue::from_str(&format!("\"etag-{num}\"")).unwrap(),
                        );
                        resp
                    },
                ),
            )
            .route(
                "/api/images/uploads/{id}/complete",
                post(
                    |State(st): State<MockR2State>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(req): Json<CompleteUploadRequest>| async move {
                        assert_eq!(id, st.upload_id);
                        *st.completed.lock().await = Some(req);
                        Json(serde_json::json!({ "ok": true }))
                    },
                ),
            )
            .with_state(state.clone());

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("installer.iso");
        let payload: Vec<u8> = (0..(4096 * 2 + 1234)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file_path, &payload).unwrap();
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let client = Client::with_auth(
            &base_url,
            ClientAuth {
                token: Some("labtok_secret_must_never_leak".into()),
                cf_client_id: Some("cf-id-secret".into()),
                cf_client_secret: Some("cf-secret".into()),
                ca_cert: None,
            },
        )
        .unwrap();

        let (resp, _): (Value, Value) = upload_resumable(
            &client,
            "/api/images/uploads",
            &file_path,
            StartUploadRequest {
                purpose: UploadPurpose::Iso,
                size_bytes: 0,
                sha256: None,
                grant_id: None,
                catalog_id: Some("win11-24h2".into()),
                pack_id: None,
                profile_id: None,
                os: None,
                file_name: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(
            state.leaked_auth.load(Ordering::SeqCst),
            0,
            "presigned R2 PUT must never carry Authorization or CF-Access headers"
        );
        assert_eq!(state.part2_attempts.load(Ordering::SeqCst), 2);

        let parts = state.parts.lock().await;
        let mut reassembled = Vec::new();
        for n in 1..=3 {
            reassembled.extend_from_slice(&parts[&n]);
        }
        assert_eq!(reassembled, payload);

        let done = state.completed.lock().await.clone().unwrap();
        assert_eq!(done.sha256, expected_sha);
        assert_eq!(done.parts.len(), 3);
        srv.abort();
    }

    #[derive(Clone)]
    struct MockChunkedState {
        upload_id: Uuid,
        chunk_size: u64,
        buf: Arc<Mutex<Vec<u8>>>,
        injected_500: Arc<AtomicUsize>,
    }

    #[derive(serde::Deserialize)]
    struct OffsetQ {
        offset: u64,
    }

    #[tokio::test]
    async fn chunked_upload_resumes_via_head_after_transient_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = MockChunkedState {
            upload_id: Uuid::new_v4(),
            chunk_size: 2048,
            buf: Arc::new(Mutex::new(Vec::new())),
            injected_500: Arc::new(AtomicUsize::new(0)),
        };

        let app = Router::new()
            .route(
                "/api/packs/uploads",
                post(|State(st): State<MockChunkedState>, Json(_): Json<StartUploadRequest>| async move {
                    (
                        StatusCode::CREATED,
                        Json(StartUploadResponse {
                            upload_id: st.upload_id,
                            mode: UploadMode::Chunked,
                            part_size_bytes: st.chunk_size,
                            expires_at: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
                        }),
                    )
                }),
            )
            .route(
                "/api/packs/uploads/{id}",
                patch(
                    |State(st): State<MockChunkedState>,
                     AxumPath(id): AxumPath<Uuid>,
                     Query(q): Query<OffsetQ>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        assert_eq!(id, st.upload_id);
                        let claimed = headers
                            .get("x-chunk-sha256")
                            .and_then(|v| v.to_str().ok())
                            .unwrap();
                        assert_eq!(claimed, hex::encode(Sha256::digest(&body)));

                        let mut buf = st.buf.lock().await;
                        if q.offset != buf.len() as u64 {
                            return StatusCode::CONFLICT.into_response();
                        }
                        buf.extend_from_slice(&body);
                        // Simulate a mid-transfer disconnect AFTER server committed chunk 2:
                        // client must query HEAD Upload-Offset and advance to chunk 3.
                        if q.offset == st.chunk_size
                            && st.injected_500.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        let mut resp = StatusCode::NO_CONTENT.into_response();
                        resp.headers_mut().insert(
                            "upload-offset",
                            HeaderValue::from_str(&buf.len().to_string()).unwrap(),
                        );
                        resp
                    },
                )
                .head(|State(st): State<MockChunkedState>, AxumPath(id): AxumPath<Uuid>| async move {
                    assert_eq!(id, st.upload_id);
                    let len = st.buf.lock().await.len();
                    let mut resp = StatusCode::OK.into_response();
                    resp.headers_mut().insert(
                        "upload-offset",
                        HeaderValue::from_str(&len.to_string()).unwrap(),
                    );
                    resp
                }),
            )
            .route(
                "/api/packs/uploads/{id}/complete",
                post(
                    |State(st): State<MockChunkedState>,
                     AxumPath(id): AxumPath<Uuid>,
                     Json(req): Json<CompleteUploadRequest>| async move {
                        assert_eq!(id, st.upload_id);
                        let actual = hex::encode(Sha256::digest(&*st.buf.lock().await));
                        assert_eq!(req.sha256, actual);
                        Json(serde_json::json!({ "sha256": actual }))
                    },
                ),
            )
            .with_state(state.clone());

        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("installer.msi");
        let payload: Vec<u8> = (0..(2048 * 3 + 777))
            .map(|i| ((i * 7) % 253) as u8)
            .collect();
        std::fs::write(&file_path, &payload).unwrap();
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let client = Client::new(&base_url).unwrap();
        let (resp, _): (Value, Value) = upload_resumable(
            &client,
            "/api/packs/uploads",
            &file_path,
            StartUploadRequest {
                purpose: UploadPurpose::PackArtifact,
                size_bytes: 0,
                sha256: None,
                grant_id: None,
                catalog_id: None,
                pack_id: Some(Uuid::new_v4()),
                profile_id: None,
                os: Some(lab_core::OsFamily::Windows),
                file_name: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(resp["sha256"], expected_sha);
        assert_eq!(*state.buf.lock().await, payload);
        assert_eq!(state.injected_500.load(Ordering::SeqCst), 1);
        srv.abort();
    }
}
