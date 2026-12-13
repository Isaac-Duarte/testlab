//! Phase 5 CI Anti-Bit-Rot Multi-Node Loopback-WS Integration Suite (`docs/DISTRIBUTED-DESIGN.md` §10).
//!
//! Spawns a real `labd` HTTP/WS server (backed by isolated live PostgreSQL 17 via `db::TestDb`)
//! plus 2 live `lab_node_worker::client::NodeClient` workers over real loopback `WebSockets`
//! (`/api/node/ws`), covering all seven §10 CI anti-bit-rot scenarios deterministically:
//! 1. Concurrent placement serialization + batch spread across 2 live WS nodes with in-memory `SeedSpec`.
//! 2. Node-pinned isolated group + `409 Conflict` cross-node move rejection.
//! 3. Lazy `TcpBridge` VNC/SSH console relay over WS v2 (`StreamTarget::Console` + real `ProviderConsoleDialer`).
//! 4. Cold image pull with single-flight dedupe — BOTH `302` presigned R2/S3-mock + `object_client`
//!    origin-pinning/no-bearer-leak AND `LocalFS` `Range` `206` fallback (`ServeFile`), plus scoped auth.
//! 5. 64 MiB-protocol multipart (R2 with `403` re-sign retry) and chunked (`LocalFS` `PATCH`/`HEAD`
//!    `Upload-Offset` resume) uploads + TTL reaper orphan `.part` cleanup & R2 `AbortMultipartUpload`.
//! 6. `RpcCancel` mid-flight cancellation + node offline/reconnect reconciliation.
//! 7. `GuestScriptRunner` pack install, health check, hybrid log scrubbing (UTF-8 + UTF-16LE),
//!    `pre_image_generalize` during distributed `MakeImage`, standalone runbook execution over real
//!    loopback WS `RemoteProvider`, Bearer token `403` on `/api/packs/uploads`, and TOML validation of
//!    `docs/examples/endpoint-agent.pack.toml`.

use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State as AxumState};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get as axum_get;
use lab_core::{
    ConsoleEndpoint, ConsoleProtocol, ConsoleScope, ExecOutput, Image, ImageKind, ImageState,
    JobState, MachineArchive, MachineExport, MachineState, NodeCapabilities, NodeCapacity,
    OsFamily, ProviderKind, StorageKind, TokenScope, UploadPurpose,
};
use lab_node_proto::protocol::{
    ArtifactRef, ImageRef, RemoteCreateSpec, RpcError, SeedSpec, UploadGrant, UploadedArtifact,
};
use lab_node_proto::{NodeHooks, NodeMetricsProbe, ProviderConsoleDialer, RpcContext, WelcomeInfo};
use lab_node_worker::cache::{
    ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, NodeArtifactCache,
    TransferObserver,
};
use lab_node_worker::client::{NodeClient, NodeClientConfig};
use lab_node_worker::upload::{UploadSpec, upload_artifact};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use labd::artifacts::uploads::reap_expired_uploads;
use labd::auth::CompositeAuth;
use labd::capacity::FixedProbe;
use labd::config::{ArtifactBackend, ArtifactsConfig, Config};
use labd::providers::NodeRegistry;
use labd::state::{AppState, Deps};

const TEST_BUCKET: &str = "testlab-artifacts";

// ===========================================================================
// In-process S3/R2-compatible HTTP mock server (tested with real object_store 0.14.2)
// ===========================================================================

type MultipartMap = HashMap<String, (String, BTreeMap<u32, Vec<u8>>)>;

#[derive(Clone, Default)]
struct MockS3State {
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    multiparts: Arc<Mutex<MultipartMap>>,
    aborted_uploads: Arc<Mutex<Vec<String>>>,
    next_upload: Arc<AtomicUsize>,
    get_hits: Arc<AtomicUsize>,
    leaked_auth_headers: Arc<AtomicUsize>,
    /// Optional `(part_number, remaining_403_count)` to test worker `403` re-sign retry.
    inject_part_403: Arc<StdMutex<Option<(u32, usize)>>>,
}

#[derive(serde::Deserialize, Default)]
struct S3Query {
    uploads: Option<String>,
    #[serde(rename = "uploadId")]
    upload_id: Option<String>,
    #[serde(rename = "partNumber")]
    part_number: Option<u32>,
}

struct MockS3Server {
    origin: String,
    state: MockS3State,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockS3Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockS3Server {
    async fn start() -> Self {
        let state = MockS3State::default();
        let router = Router::new()
            .route("/{bucket}", axum::routing::post(s3_bucket_post))
            .route(
                "/{bucket}/{*key}",
                axum_get(s3_get)
                    .head(s3_head)
                    .put(s3_put)
                    .post(s3_post)
                    .delete(s3_delete),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            origin,
            state,
            task,
        }
    }

    async fn put_object(&self, key: &str, data: Vec<u8>) {
        self.state.objects.lock().await.insert(key.to_owned(), data);
    }

    async fn get_object(&self, key: &str) -> Option<Vec<u8>> {
        self.state.objects.lock().await.get(key).cloned()
    }
}

fn check_presigned_no_bearer(headers: &HeaderMap, st: &MockS3State, is_presigned: bool) {
    if is_presigned
        && (headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key("cf-access-client-id")
            || headers.contains_key("cf-access-client-secret"))
    {
        st.leaked_auth_headers.fetch_add(1, Ordering::SeqCst);
    }
}

fn is_presigned_query(headers: &HeaderMap, uri_query: Option<&str>) -> bool {
    uri_query.is_some_and(|q| q.contains("X-Amz-Signature="))
        || !headers.contains_key(header::AUTHORIZATION)
}

async fn s3_head(
    AxumState(st): AxumState<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let guard = st.objects.lock().await;
    let Some(data) = guard.get(&key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&data.len().to_string()).unwrap(),
    );
    h.insert(header::ETAG, HeaderValue::from_static("\"mock-etag\""));
    h.insert(
        header::LAST_MODIFIED,
        HeaderValue::from_static("Mon, 01 Jan 2024 00:00:00 GMT"),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

async fn s3_get(
    AxumState(st): AxumState<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    req_uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    check_presigned_no_bearer(&headers, &st, is_presigned_query(&headers, req_uri.query()));
    st.get_hits.fetch_add(1, Ordering::SeqCst);

    let guard = st.objects.lock().await;
    let Some(data) = guard.get(&key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let total = data.len();
    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range_hdr.strip_prefix("bytes=")
        && let Some((start_s, end_s)) = spec.split_once('-')
        && let Ok(start) = start_s.parse::<usize>()
    {
        if start >= total {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let end = if end_s.is_empty() {
            total - 1
        } else {
            end_s.parse::<usize>().unwrap_or(total - 1).min(total - 1)
        };
        let slice = data[start..=end].to_vec();
        let mut resp = (StatusCode::PARTIAL_CONTENT, slice).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")).unwrap(),
        );
        h.insert(header::ETAG, HeaderValue::from_static("\"mock-etag\""));
        h.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Mon, 01 Jan 2024 00:00:00 GMT"),
        );
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return resp;
    }

    let mut resp = (StatusCode::OK, data.clone()).into_response();
    let h = resp.headers_mut();
    h.insert(header::ETAG, HeaderValue::from_static("\"mock-etag\""));
    h.insert(
        header::LAST_MODIFIED,
        HeaderValue::from_static("Mon, 01 Jan 2024 00:00:00 GMT"),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

async fn s3_put(
    AxumState(st): AxumState<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    req_uri: axum::http::Uri,
    Query(q): Query<S3Query>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let (Some(upload_id), Some(part_number)) = (q.upload_id, q.part_number) {
        check_presigned_no_bearer(&headers, &st, is_presigned_query(&headers, req_uri.query()));
        {
            let mut inject = st.inject_part_403.lock().unwrap();
            if let Some((target_part, remaining)) = inject.as_mut()
                && *target_part == part_number
                && *remaining > 0
            {
                *remaining -= 1;
                return StatusCode::FORBIDDEN.into_response();
            }
        }
        let mut mp = st.multiparts.lock().await;
        let Some((mp_key, parts)) = mp.get_mut(&upload_id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if *mp_key != key {
            return StatusCode::BAD_REQUEST.into_response();
        }
        parts.insert(part_number, body.to_vec());
        let mut resp = StatusCode::OK.into_response();
        resp.headers_mut().insert(
            header::ETAG,
            HeaderValue::from_str(&format!("\"part-{part_number}\"")).unwrap(),
        );
        return resp;
    }

    if let Some(copy_src) = headers
        .get("x-amz-copy-source")
        .and_then(|v| v.to_str().ok())
    {
        let decoded = copy_src.trim_start_matches('/');
        let Some(src_key) = decoded.strip_prefix(&format!("{bucket}/")) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut objs = st.objects.lock().await;
        let Some(data) = objs.get(src_key).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        objs.insert(key, data);
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
            <CopyObjectResult>\
              <ETag>\"copy-etag\"</ETag>\
              <LastModified>2024-01-01T00:00:00.000Z</LastModified>\
            </CopyObjectResult>";
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            xml,
        )
            .into_response();
    }

    st.objects.lock().await.insert(key, body.to_vec());
    let mut resp = StatusCode::OK.into_response();
    resp.headers_mut()
        .insert(header::ETAG, HeaderValue::from_static("\"put-etag\""));
    resp
}

async fn s3_post(
    AxumState(st): AxumState<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    Query(q): Query<S3Query>,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    if q.uploads.is_some() {
        let seq = st.next_upload.fetch_add(1, Ordering::SeqCst) + 1;
        let upload_id = format!("mock-mp-{seq}");
        st.multiparts
            .lock()
            .await
            .insert(upload_id.clone(), (key.clone(), BTreeMap::new()));
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
               <Bucket>{bucket}</Bucket>\
               <Key>{key}</Key>\
               <UploadId>{upload_id}</UploadId>\
             </InitiateMultipartUploadResult>"
        );
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            xml,
        )
            .into_response();
    }
    if let Some(upload_id) = q.upload_id {
        let Some((mp_key, parts)) = st.multiparts.lock().await.remove(&upload_id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if mp_key != key {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let mut full = Vec::new();
        for (_part_num, chunk) in parts {
            full.extend_from_slice(&chunk);
        }
        st.objects.lock().await.insert(key.clone(), full);
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
               <Location>/{bucket}/{key}</Location>\
               <Bucket>{bucket}</Bucket>\
               <Key>{key}</Key>\
               <ETag>\"complete-etag\"</ETag>\
             </CompleteMultipartUploadResult>"
        );
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            xml,
        )
            .into_response();
    }
    StatusCode::BAD_REQUEST.into_response()
}

async fn s3_bucket_post(
    AxumState(st): AxumState<MockS3State>,
    AxumPath(bucket): AxumPath<String>,
    body: Bytes,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let text = String::from_utf8_lossy(&body);
    let mut deleted = Vec::new();
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("<Key>") {
        rest = &rest[start + 5..];
        let Some(end) = rest.find("</Key>") else {
            break;
        };
        let key = rest[..end].to_owned();
        rest = &rest[end + 6..];
        st.objects.lock().await.remove(&key);
        deleted.push(key);
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
    );
    for k in deleted {
        xml.push_str("<Deleted><Key>");
        xml.push_str(&k);
        xml.push_str("</Key></Deleted>");
    }
    xml.push_str("</DeleteResult>");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        xml,
    )
        .into_response()
}

async fn s3_delete(
    AxumState(st): AxumState<MockS3State>,
    AxumPath((bucket, key)): AxumPath<(String, String)>,
    Query(q): Query<S3Query>,
) -> Response {
    if bucket != TEST_BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(upload_id) = q.upload_id {
        st.multiparts.lock().await.remove(&upload_id);
        st.aborted_uploads.lock().await.push(upload_id);
        return StatusCode::NO_CONTENT.into_response();
    }
    st.objects.lock().await.remove(&key);
    StatusCode::NO_CONTENT.into_response()
}

// ===========================================================================
// Live Loopback-WS Worker Harness (`lab_node_worker::client::NodeClient`)
// ===========================================================================

struct FixedMetrics {
    cap: StdMutex<NodeCapacity>,
    caps: NodeCapabilities,
}

impl FixedMetrics {
    fn new(hostname: &str, mem_total: u64, mem_avail: u64, cached_images: Vec<String>) -> Self {
        Self {
            cap: StdMutex::new(NodeCapacity {
                hostname: hostname.into(),
                memory_total_mib: mem_total,
                memory_available_mib: mem_avail,
                memory_reserved_mib: 4_096,
                disk_total_gib: 1_000,
                disk_free_gib: 800,
                cpu_threads: 16,
                max_vms: 0,
                running_vms: 0,
                cached_images,
                ..NodeCapacity::default()
            }),
            caps: NodeCapabilities {
                net_slow_tc: true,
                net_isolated: true,
                ..NodeCapabilities::default()
            },
        }
    }
}

#[async_trait]
impl NodeMetricsProbe for FixedMetrics {
    async fn sample_capacity(&self, _effective_max_vms: Option<u32>) -> NodeCapacity {
        self.cap.lock().unwrap().clone()
    }

    async fn probe_capabilities(&self) -> NodeCapabilities {
        self.caps.clone()
    }
}

struct TestWorkerHooks {
    provider: Arc<FakeProvider>,
    cache: Arc<NodeArtifactCache>,
    clients: Arc<ArtifactHttpClients>,
    work_dir: PathBuf,
    welcome: StdMutex<Option<WelcomeInfo>>,
    seen_seeds: StdMutex<Vec<SeedSpec>>,
    block_create_until_cancel: AtomicBool,
    create_entered: Arc<tokio::sync::Notify>,
    create_entered_count: AtomicUsize,
    create_cancelled: AtomicBool,
    flatten_payload: StdMutex<Vec<u8>>,
    flatten_calls: AtomicUsize,
}

#[async_trait]
impl NodeHooks for TestWorkerHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        *self.welcome.lock().unwrap() = Some(welcome.clone());
        self.clients.apply_welcome(welcome);
        Ok(())
    }

    async fn create_remote(
        &self,
        spec: &RemoteCreateSpec,
        ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        if let Some(seed) = &spec.seed {
            lab_node_worker::seed::validate_seed_spec(seed).map_err(RpcError::from)?;
            self.seen_seeds.lock().unwrap().push(seed.clone());
        }
        if self.block_create_until_cancel.load(Ordering::SeqCst) {
            self.create_entered_count.fetch_add(1, Ordering::SeqCst);
            self.create_entered.notify_waiters();
            ctx.progress(0.1).await;
            ctx.log("Waiting for cancel signal in worker create_remote")
                .await;
            ctx.cancel_token().cancelled().await;
            self.create_cancelled.store(true, Ordering::SeqCst);
            return Err(RpcError::backend("Create cancelled via RpcCancel", None));
        }
        let mut local_spec = spec.clone();
        if let Some(ImageRef::Artifact { sha256, format, .. }) = &local_spec.base_image {
            local_spec.base_image = Some(ImageRef::LocalPath {
                path: self
                    .work_dir
                    .join(format!("{sha256}.{format}"))
                    .to_string_lossy()
                    .into_owned(),
            });
        }
        let local = local_spec.try_into_local_create_spec()?;
        let backend_ref = self.provider.create(&local).await.map_err(RpcError::from)?;
        if let Some(seed) = &spec.seed {
            if let Some((_, meta_bytes)) = seed.files.iter().find(|(k, _)| k == "meta-data") {
                let meta = String::from_utf8_lossy(meta_bytes);
                if let Some(host) = meta
                    .lines()
                    .find_map(|l| l.strip_prefix("local-hostname:"))
                    .map(|s| s.trim().trim_matches('"'))
                    .filter(|s| !s.is_empty())
                {
                    self.provider
                        .hostnames
                        .lock()
                        .unwrap()
                        .insert(backend_ref.clone(), host.to_owned());
                }
            } else if let Some((_, xml_bytes)) = seed.files.iter().find(|(k, _)| {
                k.eq_ignore_ascii_case("unattend.xml") || k.eq_ignore_ascii_case("autounattend.xml")
            }) {
                let xml = String::from_utf8_lossy(xml_bytes);
                if let Some(start) = xml.find("<ComputerName>")
                    && let Some(end) = xml[start + 14..].find("</ComputerName>")
                {
                    let host = xml[start + 14..start + 14 + end].trim();
                    if !host.is_empty() {
                        self.provider
                            .hostnames
                            .lock()
                            .unwrap()
                            .insert(backend_ref.clone(), host.to_owned());
                    }
                }
            }
        }
        Ok(Some(backend_ref))
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        match image {
            ImageRef::Artifact {
                sha256,
                format,
                size_bytes,
                ..
            } => {
                let observer = TransferObserver::from_rpc_ctx(ctx);
                self.cache
                    .ensure_artifact(
                        &self.clients,
                        sha256,
                        format,
                        *size_bytes,
                        &observer,
                        ctx.cancel_token(),
                    )
                    .await
                    .map(|_| ())
                    .map_err(RpcError::from)
            }
            ImageRef::LocalPath { .. } | ImageRef::Oci { .. } => Ok(()),
        }
    }

    async fn flatten_and_upload(
        &self,
        _backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        self.flatten_calls.fetch_add(1, Ordering::SeqCst);
        let payload = self.flatten_payload.lock().unwrap().clone();
        let tmp = self
            .work_dir
            .join(format!("flatten-{}.qcow2", upload.grant_id));
        tokio::fs::write(&tmp, &payload)
            .await
            .map_err(|e| RpcError::backend(format!("write flatten file: {e}"), None))?;
        let observer = TransferObserver::from_rpc_ctx(ctx);
        let grant_uuid = Uuid::parse_str(&upload.grant_id)
            .map_err(|e| RpcError::invalid(format!("bad grant_id: {e}"), None))?;
        let spec = UploadSpec::new(&tmp, UploadPurpose::Golden, grant_uuid, upload.max_bytes);
        let res = upload_artifact(&self.clients, &spec, &observer, ctx.cancel_token())
            .await
            .map_err(RpcError::from)?;
        let _ = tokio::fs::remove_file(&tmp).await;
        Ok(res)
    }

    async fn export_and_upload(
        &self,
        _backend_ref: &str,
        upload: &UploadGrant,
        ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        let payload = b"fake-archive-tar-content-for-distributed-test".to_vec();
        let tmp = self
            .work_dir
            .join(format!("archive-{}.tar", upload.grant_id));
        tokio::fs::write(&tmp, &payload)
            .await
            .map_err(|e| RpcError::backend(format!("write archive file: {e}"), None))?;
        let observer = TransferObserver::from_rpc_ctx(ctx);
        let grant_uuid = Uuid::parse_str(&upload.grant_id)
            .map_err(|e| RpcError::invalid(format!("bad grant_id: {e}"), None))?;
        let spec = UploadSpec::new(&tmp, UploadPurpose::Archive, grant_uuid, upload.max_bytes);
        let res = upload_artifact(&self.clients, &spec, &observer, ctx.cancel_token())
            .await
            .map_err(RpcError::from)?;
        let _ = tokio::fs::remove_file(&tmp).await;
        Ok(res)
    }

    async fn import_from_artifact(
        &self,
        export: &MachineExport,
        artifact: &ArtifactRef,
        _base_image: Option<&ImageRef>,
        ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        let dest = self
            .work_dir
            .join(format!("restore-{}.tar", &artifact.sha256[..12]));
        let observer = TransferObserver::from_rpc_ctx(ctx);
        self.cache
            .download_artifact_to_path(
                &self.clients,
                &format!("/api/node/artifacts/{}", artifact.sha256),
                &artifact.sha256,
                artifact.size_bytes,
                &dest,
                false,
                &observer,
                ctx.cancel_token(),
            )
            .await
            .map_err(RpcError::from)?;
        self.provider.add_existing(
            &export.backend_ref,
            MachineState::Stopped,
            lab_core::Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 20,
            },
        );
        let _ = tokio::fs::remove_file(&dest).await;
        Ok(export.backend_ref.clone())
    }
}

struct LiveWorker {
    token: String,
    provider: Arc<FakeProvider>,
    cache: Arc<NodeArtifactCache>,
    clients: Arc<ArtifactHttpClients>,
    hooks: Arc<TestWorkerHooks>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for LiveWorker {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

struct HeaderOrTokenAuth {
    header: HeaderIdentity,
    composite: CompositeAuth,
}

#[async_trait]
impl labd::auth::IdentityResolver for HeaderOrTokenAuth {
    async fn identify(
        &self,
        peer: Option<SocketAddr>,
        h: &HeaderMap,
    ) -> lab_core::LabResult<Option<labd::auth::ResolvedAuth>> {
        if let Some(found) = self.header.identify(peer, h).await? {
            return Ok(Some(found));
        }
        self.composite.identify(peer, h).await
    }
}

struct LoopbackCluster {
    app: TestApp,
    base_url: String,
    ws_url: String,
    worker_a: LiveWorker,
    worker_b: LiveWorker,
    s3: Option<MockS3Server>,
    server_task: tokio::task::JoinHandle<()>,
}

impl Drop for LoopbackCluster {
    fn drop(&mut self) {
        self.worker_a.shutdown.cancel();
        self.worker_b.shutdown.cancel();
        self.server_task.abort();
    }
}

struct ClusterOpts {
    mem_a: (u64, u64),
    mem_b: (u64, u64),
    guacd_addr: Option<String>,
    use_r2: bool,
    use_real_library: bool,
    part_size_bytes: Option<u64>,
}

impl Default for ClusterOpts {
    fn default() -> Self {
        Self {
            mem_a: (32_768, 20_480),
            mem_b: (32_768, 20_480),
            guacd_addr: None,
            use_r2: false,
            use_real_library: false,
            part_size_bytes: Some(4096),
        }
    }
}

fn spawn_live_worker(
    base_url: &str,
    ws_url: &str,
    node_id: &str,
    node_name: &str,
    token: &str,
    mem: (u64, u64),
    allow_storage_origin: Option<String>,
) -> LiveWorker {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(FakeProvider::new());
    let metrics = Arc::new(FixedMetrics::new(node_id, mem.0, mem.1, vec![]));
    let dialer = Arc::new(ProviderConsoleDialer::new(provider.clone()));
    let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(dir.path())));
    let mut art_cfg = ArtifactClientConfig::new(base_url, token);
    art_cfg.allow_storage_origin = allow_storage_origin;
    art_cfg.retry_min_delay = Duration::from_millis(20);
    art_cfg.retry_max_delay = Duration::from_millis(100);
    let clients = Arc::new(ArtifactHttpClients::new(art_cfg).unwrap());
    let hooks = Arc::new(TestWorkerHooks {
        provider: provider.clone(),
        cache: cache.clone(),
        clients: clients.clone(),
        work_dir: dir.path().to_path_buf(),
        welcome: StdMutex::new(None),
        seen_seeds: StdMutex::new(Vec::new()),
        block_create_until_cancel: AtomicBool::new(false),
        create_entered: Arc::new(tokio::sync::Notify::new()),
        create_entered_count: AtomicUsize::new(0),
        create_cancelled: AtomicBool::new(false),
        flatten_payload: StdMutex::new(vec![0x51u8; 4096 * 2 + 512]),
        flatten_calls: AtomicUsize::new(0),
    });

    let mut cfg = NodeClientConfig::new(
        ws_url,
        node_id,
        node_name,
        token,
        vec![OsFamily::Linux, OsFamily::Windows],
    );
    cfg.staging_dir = dir.path().join("xfer");
    cfg.heartbeat_interval = Duration::from_secs(5);
    cfg.liveness_timeout = Duration::from_secs(30);

    let client = NodeClient::new(cfg, provider.clone(), metrics, dialer).with_hooks(hooks.clone());
    let shutdown = CancellationToken::new();
    let sd = shutdown.clone();
    let task = tokio::spawn(async move {
        let _ = client.run_forever(sd).await;
    });

    LiveWorker {
        token: token.to_owned(),
        provider,
        cache,
        clients,
        hooks,
        shutdown,
        task,
        _dir: dir,
    }
}

async fn wait_node_online(state: &AppState, node_id: &str, expect_online: bool) {
    for _ in 0..300 {
        let is_online = state
            .nodes
            .get(node_id)
            .is_some_and(|h| h.is_online() && (!expect_online || h.v2_session().is_some()));
        if is_online == expect_online {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("node {node_id} did not reach online={expect_online} in time");
}

impl LoopbackCluster {
    async fn start(opts: ClusterOpts) -> Self {
        let s3 = if opts.use_r2 {
            Some(MockS3Server::start().await)
        } else {
            None
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let test_db = db::TestDb::create().await.expect("create test db");
        let artifacts_cfg = if let Some(ref mock) = s3 {
            ArtifactsConfig {
                backend: ArtifactBackend::R2,
                endpoint: Some(mock.origin.clone()),
                bucket: Some(TEST_BUCKET.into()),
                region: "auto".into(),
                access_key_id: Some("mock-key-id".into()),
                secret_access_key: Some("mock-secret-key".into()),
                secret_access_key_file: None,
                allow_http: true,
                test_part_size_bytes: opts.part_size_bytes,
            }
        } else {
            ArtifactsConfig {
                backend: ArtifactBackend::LocalFs,
                test_part_size_bytes: opts.part_size_bytes,
                ..ArtifactsConfig::default()
            }
        };

        let mut config = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            memory_reserve_mib: 4_096,
            artifacts: artifacts_cfg,
            ..Config::default()
        };
        if let Some(g) = opts.guacd_addr {
            config.guacd_addr = g;
        }
        let pool = test_db.pool.clone();
        let (alice, _) = db::upsert_user(&pool, ALICE, "alice").await.unwrap();
        let _ = db::upsert_user(&pool, BOB, "bob").await.unwrap();

        let (_, join_a) = db::create_join_token(
            &pool,
            alice.id,
            Some("Worker A"),
            Some(ProviderKind::Libvirt),
            900,
        )
        .await
        .unwrap();
        let (_, tok_a) = db::claim_join_token_and_register_node(
            &pool,
            &join_a,
            "node-a",
            "Worker A",
            ProviderKind::Libvirt,
            "x86_64",
            4_096,
            None,
        )
        .await
        .unwrap();

        let (_, join_b) = db::create_join_token(
            &pool,
            alice.id,
            Some("Worker B"),
            Some(ProviderKind::Libvirt),
            900,
        )
        .await
        .unwrap();
        let (_, tok_b) = db::claim_join_token_and_register_node(
            &pool,
            &join_b,
            "node-b",
            "Worker B",
            ProviderKind::Libvirt,
            "x86_64",
            4_096,
            None,
        )
        .await
        .unwrap();

        let nodes = Arc::new(NodeRegistry::new());
        let probe = Arc::new(FixedProbe::new(roomy_host()));
        let auth = Arc::new(HeaderOrTokenAuth {
            header: HeaderIdentity,
            composite: CompositeAuth::new(pool.clone(), None),
        });
        let images: Arc<dyn labd::images::ImageCatalog> = if opts.use_real_library {
            for (cat_id, name) in [
                ("ubuntu-24.04-server", "Ubuntu 24.04 Server"),
                ("win11-24h2", "Windows 11 24H2"),
            ] {
                let fake_golden = dir.path().join("goldens").join(format!("{cat_id}.qcow2"));
                std::fs::create_dir_all(fake_golden.parent().unwrap()).unwrap();
                std::fs::write(&fake_golden, b"fake-golden-qcow2").unwrap();
                labd::images::store::insert_image(
                    &pool,
                    &labd::images::store::ImageRecord {
                        image: Image {
                            id: Uuid::new_v4(),
                            catalog_id: cat_id.into(),
                            kind: ImageKind::Golden,
                            name: name.into(),
                            path: fake_golden.to_string_lossy().into_owned(),
                            state: ImageState::Ready,
                            size_bytes: Some(17),
                            sha256: Some("e".repeat(64)),
                            managed: true,
                            used_by: 0,
                            used_by_names: vec![],
                            job_id: None,
                            error: None,
                            created_at: db::now(),
                            custom: None,
                            custom_iso: None,
                            baked_packs: vec![],
                            required_node_labels: vec![],
                        },
                        source_url: None,
                        built_from: None,
                    },
                )
                .await
                .unwrap();
            }
            Arc::new(labd::images::ImageLibrary::new(
                labd::catalog::Catalog::embedded().clone(),
                dir.path(),
            ))
        } else {
            Arc::new(FakeImages)
        };
        let state = AppState::try_new(Deps {
            config,
            db: pool.clone(),
            nodes,
            auth,
            probe: probe.clone(),
            images,
            secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
        })
        .unwrap();
        labd::lifecycle::init(&state).await.unwrap();
        let router = labd::app(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let ws_url = format!("ws://{addr}/api/node/ws");
        let r_srv = router.clone();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                r_srv.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let allow_origin = s3.as_ref().map(|m| m.origin.clone());
        let worker_a = spawn_live_worker(
            &base_url,
            &ws_url,
            "node-a",
            "Worker A",
            &tok_a,
            opts.mem_a,
            allow_origin.clone(),
        );
        let worker_b = spawn_live_worker(
            &base_url,
            &ws_url,
            "node-b",
            "Worker B",
            &tok_b,
            opts.mem_b,
            allow_origin,
        );

        wait_node_online(&state, "node-a", true).await;
        wait_node_online(&state, "node-b", true).await;

        let app = TestApp::from_parts_with_db(
            state,
            worker_a.provider.clone(),
            probe,
            router,
            dir,
            test_db,
        );

        Self {
            app,
            base_url,
            ws_url,
            worker_a,
            worker_b,
            s3,
            server_task,
        }
    }
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

// ===========================================================================
// Scenario 1: Concurrent placement serialization + batch spread + in-memory SeedSpec
// ===========================================================================

#[tokio::test]
async fn loopback_ws_concurrent_placement_and_batch_spread_with_seed_spec() {
    // Tight RAM: each node has 7_000 MiB available - 4_096 MiB reserve = 2_904 MiB usable
    // (fits at most one 2_048 MiB small VM per node).
    let cluster = LoopbackCluster::start(ClusterOpts {
        mem_a: (16_384, 7_000),
        mem_b: (16_384, 7_000),
        use_real_library: true,
        ..ClusterOpts::default()
    })
    .await;

    // Raise Alice's quota so 3 concurrent creates are governed purely by node RAM serialization.
    let (_, me) = get(&cluster.app, "/api/me", ALICE).await;
    let alice_id = me["id"].as_str().unwrap();
    let (s, _) = call(
        &cluster.app,
        "PATCH",
        &format!("/api/users/{alice_id}"),
        Some(ALICE),
        Some(json!({ "quota": { "max_vcpus": 32, "max_memory_mib": 65536, "max_disk_gib": 500, "max_running": 10 } })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Hold creating jobs on a deterministic barrier so all 3 concurrent POST /api/machines
    // requests contend on `scheduler_lock` while the first 2 are still in `creating` state.
    let barrier = FakeBarrier::new();
    *cluster
        .worker_a
        .provider
        .create_gate
        .lock()
        .expect("lock gate") = Some(barrier.clone());
    *cluster
        .worker_b
        .provider
        .create_gate
        .lock()
        .expect("lock gate") = Some(barrier.clone());

    // Fire 3 concurrent creates simultaneously: exactly 2 must be placed (1 on node-a, 1 on node-b)
    // and the 3rd must be rejected with 409 capacity (no overcommit race!).
    let (r1, r2, r3) = tokio::join!(
        post(&cluster.app, "/api/machines", ALICE, linux("conc-1")),
        post(&cluster.app, "/api/machines", ALICE, linux("conc-2")),
        post(&cluster.app, "/api/machines", ALICE, linux("conc-3")),
    );
    *cluster
        .worker_a
        .provider
        .create_gate
        .lock()
        .expect("lock gate") = None;
    *cluster
        .worker_b
        .provider
        .create_gate
        .lock()
        .expect("lock gate") = None;
    barrier.release();
    let results = [r1, r2, r3];
    let accepted: Vec<_> = results
        .iter()
        .filter(|(s, _)| *s == StatusCode::ACCEPTED)
        .collect();
    let rejected: Vec<_> = results
        .iter()
        .filter(|(s, _)| *s == StatusCode::CONFLICT)
        .collect();
    assert_eq!(accepted.len(), 2, "expected 2 accepted, got: {results:?}");
    assert_eq!(
        rejected.len(),
        1,
        "expected 1 capacity conflict, got: {results:?}"
    );

    let mut placed_nodes: Vec<&str> = accepted
        .iter()
        .map(|(_, v)| v["machine"]["node_id"].as_str().unwrap())
        .collect();
    placed_nodes.sort_unstable();
    assert_eq!(placed_nodes, vec!["node-a", "node-b"]);

    for (_, v) in &accepted {
        let j = wait_job(&cluster.app, v["job"]["id"].as_str().unwrap()).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    }

    // Verify in-memory SeedSpec arrived over WS on both remote workers and zero seed files were
    // written onto labd's disk!
    assert_eq!(cluster.worker_a.hooks.seen_seeds.lock().unwrap().len(), 1);
    assert_eq!(cluster.worker_b.hooks.seen_seeds.lock().unwrap().len(), 1);
    let seeds_dir = cluster.app.state.config.data_dir.join("seeds");
    assert!(
        !seeds_dir.exists() || std::fs::read_dir(&seeds_dir).unwrap().next().is_none(),
        "controller must not write plaintext seed files to disk for remote workers"
    );

    // Now test batch spread across 2 live WS nodes: each node has 9_000 - 4_096 = 4_904 MiB usable
    // (fits 2 small 2048 MiB VMs each), so a batch of 4 MUST spread 2 on node-a and 2 on node-b
    // via virtual pending RAM accounting!
    let cluster2 = LoopbackCluster::start(ClusterOpts {
        mem_a: (16_384, 9_000),
        mem_b: (16_384, 9_000),
        ..ClusterOpts::default()
    })
    .await;
    let (_, me2) = get(&cluster2.app, "/api/me", ALICE).await;
    let (s, _) = call(
        &cluster2.app,
        "PATCH",
        &format!("/api/users/{}", me2["id"].as_str().unwrap()),
        Some(ALICE),
        Some(json!({ "quota": { "max_vcpus": 32, "max_memory_mib": 65536, "max_disk_gib": 500, "max_running": 10 } })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, batch) = post(
        &cluster2.app,
        "/api/machines/batch",
        ALICE,
        json!({ "machine": linux("spread"), "count": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{batch}");
    let items = batch["machines"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    let on_a = items
        .iter()
        .filter(|it| it["machine"]["node_id"] == "node-a")
        .count();
    let on_b = items
        .iter()
        .filter(|it| it["machine"]["node_id"] == "node-b")
        .count();
    assert_eq!(on_a, 2, "expected 2 machines on node-a: {batch}");
    assert_eq!(on_b, 2, "expected 2 machines on node-b: {batch}");
    for it in items {
        let j = wait_job(&cluster2.app, it["job"]["id"].as_str().unwrap()).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    }
}

// ===========================================================================
// Scenario 2: Node-pinned isolated group + 409 cross-node move rejection
// ===========================================================================

#[tokio::test]
async fn loopback_ws_node_pinned_isolated_group_and_409_cross_node_rejection() {
    let cluster = LoopbackCluster::start(ClusterOpts::default()).await;

    let mut req_a1 = linux("iso-a1");
    req_a1["node_id"] = json!("node-a");
    let (s, a1) = post(&cluster.app, "/api/machines", ALICE, req_a1).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{a1}");
    assert_eq!(
        wait_job(&cluster.app, a1["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let id_a1 = a1["machine"]["id"].as_str().unwrap();

    let mut req_a2 = linux("iso-a2");
    req_a2["node_id"] = json!("node-a");
    let (s, a2) = post(&cluster.app, "/api/machines", ALICE, req_a2).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{a2}");
    assert_eq!(
        wait_job(&cluster.app, a2["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let id_a2 = a2["machine"]["id"].as_str().unwrap();

    let mut req_b1 = linux("iso-b1");
    req_b1["node_id"] = json!("node-b");
    let (s, b1) = post(&cluster.app, "/api/machines", ALICE, req_b1).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b1}");
    assert_eq!(
        wait_job(&cluster.app, b1["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let id_b1 = b1["machine"]["id"].as_str().unwrap();

    // Put iso-a1 into isolated group "lab-iso" -> pins group to node-a.
    let (s, v) = call(
        &cluster.app,
        "PUT",
        &format!("/api/machines/{id_a1}/network"),
        Some(ALICE),
        Some(json!({ "mode": "isolated", "group": "lab-iso" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Attempt to move iso-b1 (on node-b) into "lab-iso" -> 409 Conflict!
    let (s, err) = call(
        &cluster.app,
        "PUT",
        &format!("/api/machines/{id_b1}/network"),
        Some(ALICE),
        Some(json!({ "mode": "isolated", "group": "lab-iso" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");
    assert!(
        err["message"].as_str().unwrap().contains("Worker A")
            || err["hint"].as_str().unwrap_or("").contains("Worker A"),
        "409 error should name the pinned node: {err}"
    );

    // Same-node machine iso-a2 joins "lab-iso" cleanly.
    let (s, v) = call(
        &cluster.app,
        "PUT",
        &format!("/api/machines/{id_a2}/network"),
        Some(ALICE),
        Some(json!({ "mode": "isolated", "group": "lab-iso" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

// ===========================================================================
// Scenario 3: Lazy TcpBridge VNC/SSH console relay over real loopback WS v2
// ===========================================================================

#[tokio::test]
async fn loopback_ws_lazy_tcp_bridge_console_relay() {
    // 1. Start a real loopback TCP server simulating the worker's VNC listener.
    let vnc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vnc_port = vnc_listener.local_addr().unwrap().port();
    let vnc_accepts = Arc::new(AtomicUsize::new(0));
    let vnc_accepts_bg = vnc_accepts.clone();
    let vnc_task = tokio::spawn(async move {
        let (mut sock, _) = vnc_listener.accept().await.unwrap();
        vnc_accepts_bg.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 64];
        let n = sock.read(&mut buf).await.unwrap();
        let mut reply = b"VNC-ECHO:".to_vec();
        reply.extend_from_slice(&buf[..n]);
        sock.write_all(&reply).await.expect("write VNC echo");
        // Hold socket open until peer closes or task aborts on drop.
        while let Ok(n) = sock.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });
    let vnc_guard = AbortOnDrop(vnc_task);

    // 2. Start shared mock guacd server that dials labd's lazily bound TcpBridge.
    let mut mock_guacd = spawn_mock_guacd_bridge(b"RFB 003.008\n").await;
    let echo_rx = mock_guacd.bridge_echo.take().expect("bridge echo rx");

    let cluster = LoopbackCluster::start(ClusterOpts {
        guacd_addr: Some(mock_guacd.addr.clone()),
        ..ClusterOpts::default()
    })
    .await;

    // Configure node-a's FakeProvider to report our real local VNC listener.
    *cluster.worker_a.provider.consoles.lock().unwrap() = Some(vec![ConsoleEndpoint {
        protocol: ConsoleProtocol::Vnc,
        host: "127.0.0.1".into(),
        port: vnc_port,
        username: None,
        password: None,
        scope: ConsoleScope::HostLoopback,
    }]);

    let mut req = linux("console-vm");
    req["node_id"] = json!("node-a");
    let (s, created) = post(&cluster.app, "/api/machines", ALICE, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    assert_eq!(
        wait_job(&cluster.app, created["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let machine_id = created["machine"]["id"].as_str().unwrap();

    // Ticket minting must be LAZY: zero dials to the worker VNC socket until WS connects!
    let (s, ticket) = post(
        &cluster.app,
        &format!("/api/machines/{machine_id}/console"),
        ALICE,
        json!({ "protocol": "vnc", "width": 1280, "height": 720, "dpi": 96 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ticket}");
    tokio::task::yield_now().await;
    assert_eq!(
        vnc_accepts.load(Ordering::SeqCst),
        0,
        "TcpBridge must NOT dial the worker console socket before browser WS connects"
    );

    // Connect browser console WebSocket to labd -> triggers lazy TcpBridge -> WS v2 StreamOpen
    // -> real ProviderConsoleDialer on node-a -> local VNC TCP server!
    let ws_path = ticket["ws_url"].as_str().unwrap();
    let ws_token = ticket["token"].as_str().unwrap();
    let full_ws = format!(
        "{}{ws_path}?token={ws_token}",
        cluster.base_url.replacen("http://", "ws://", 1)
    );
    let mut ws_req = full_ws.into_client_request().unwrap();
    ws_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&cluster.base_url).unwrap(),
    );
    ws_req
        .headers_mut()
        .insert(TEST_USER_HEADER, HeaderValue::from_static(ALICE));
    let (ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(5), echo_rx)
        .await
        .expect("timed out waiting for console TcpBridge relay")
        .unwrap();
    assert_eq!(echoed, "VNC-ECHO:RFB 003.008\n");
    assert_eq!(vnc_accepts.load(Ordering::SeqCst), 1);

    drop(ws);
    drop(mock_guacd);
    drop(vnc_guard);
}

// ===========================================================================
// Scenario 4: Cold image pull + single-flight dedupe (R2 302 + LocalFS Range 206) + Scoped Auth
// ===========================================================================

#[tokio::test]
async fn loopback_ws_cold_image_pull_dedupe_r2_302_and_localfs_range_206_and_scoped_auth() {
    // --- Part A: R2 mode (302 presigned GET + origin pinning + zero bearer leak + dedupe + scoped auth) ---
    let r2_cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: true,
        ..ClusterOpts::default()
    })
    .await;
    let mock_s3 = r2_cluster.s3.as_ref().unwrap();

    // Verify Welcome advertised the R2 artifact_storage_origin to live workers.
    let welcome_a = r2_cluster
        .worker_a
        .hooks
        .welcome
        .lock()
        .unwrap()
        .clone()
        .expect("worker_a received Welcome");
    assert_eq!(
        welcome_a.artifact_storage_origin.as_deref(),
        Some(mock_s3.origin.as_str())
    );

    let golden_bytes: Vec<u8> = (0..18_000).map(|i| (i % 251) as u8).collect();
    let golden_sha = hex::encode(Sha256::digest(&golden_bytes));
    let golden_key = labd::artifacts::golden_key(&golden_sha).unwrap();
    mock_s3.put_object(&golden_key, golden_bytes.clone()).await;

    labd::images::store::insert_image(
        &r2_cluster.app.state.db,
        &labd::images::store::ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "Ubuntu R2 Golden".into(),
                path: golden_key.clone(),
                state: ImageState::Ready,
                size_bytes: Some(golden_bytes.len() as u64),
                sha256: Some(golden_sha.clone()),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    // Fire 2 concurrent cold pulls for the same sha256 on worker_a -> single-flight dedupe = 1 GET!
    let cancel = CancellationToken::new();
    let obs = TransferObserver::noop();
    let (p1, p2) = tokio::join!(
        r2_cluster.worker_a.cache.ensure_artifact(
            &r2_cluster.worker_a.clients,
            &golden_sha,
            "qcow2",
            golden_bytes.len() as u64,
            &obs,
            &cancel,
        ),
        r2_cluster.worker_a.cache.ensure_artifact(
            &r2_cluster.worker_a.clients,
            &golden_sha,
            "qcow2",
            golden_bytes.len() as u64,
            &obs,
            &cancel,
        ),
    );
    let p1 = p1.expect("pull 1 succeeded");
    let p2 = p2.expect("pull 2 succeeded");
    assert_eq!(p1, p2);
    assert_eq!(std::fs::read(&p1).unwrap(), golden_bytes);
    assert_eq!(
        mock_s3.state.get_hits.load(Ordering::SeqCst),
        1,
        "single-flight dedupe must fetch cold R2 artifact exactly once"
    );
    assert_eq!(
        mock_s3.state.leaked_auth_headers.load(Ordering::SeqCst),
        0,
        "object_client must NEVER leak Bearer or CF-Access headers to presigned R2 URLs"
    );

    // Scoped authorization check: an active restore archive assigned to node-a must be 302 for
    // node-a and 404 (not authorized) for node-b!
    let mut scoped_req = linux("scoped-vm");
    scoped_req["node_id"] = json!("node-a");
    let (s, scoped_v) = post(&r2_cluster.app, "/api/machines", ALICE, scoped_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{scoped_v}");
    assert_eq!(
        wait_job(&r2_cluster.app, scoped_v["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let scoped_id: Uuid = scoped_v["machine"]["id"].as_str().unwrap().parse().unwrap();
    let scoped_machine = db::get_machine(&r2_cluster.app.state.db, scoped_id)
        .await
        .unwrap()
        .unwrap();

    let arch_bytes = b"secret-vm-archive-owned-by-node-a".to_vec();
    let arch_sha = hex::encode(Sha256::digest(&arch_bytes));
    let arch_key = labd::artifacts::archive_key(&scoped_id.to_string()).unwrap();
    mock_s3.put_object(&arch_key, arch_bytes.clone()).await;

    let arch_dir = r2_cluster
        .app
        .state
        .config
        .data_dir
        .join("archive")
        .join("scoped-vm");
    std::fs::create_dir_all(&arch_dir).unwrap();
    let manifest = labd::services::archive::MachineManifest {
        format: 1,
        kind: "machine".into(),
        machine: scoped_machine,
        guest: None,
        snapshots: vec![],
        export: MachineExport {
            backend_ref: "scoped-vm".into(),
            size_bytes: arch_bytes.len() as u64,
            base_image: None,
            definition: String::new(),
            files: vec![],
        },
        golden: None,
        flat_bytes: arch_bytes.len() as u64,
        overlay_bytes: None,
        archived_at: db::now(),
        archived_by: ALICE.into(),
        archive_object_key: Some(arch_key.clone()),
        archive_sha256: Some(arch_sha.clone()),
        archive_size_bytes: Some(arch_bytes.len() as u64),
    };
    std::fs::write(
        arch_dir.join(labd::services::archive::MANIFEST),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    db::set_archive(
        &r2_cluster.app.state.db,
        scoped_id,
        &MachineArchive {
            path: arch_dir.to_string_lossy().into_owned(),
            size_bytes: arch_bytes.len() as u64,
            archived_at: db::now(),
            snapshots: vec![],
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE machines SET restore_target_node_id = $1 WHERE id = $2")
        .bind("node-a")
        .bind(scoped_id)
        .execute(&r2_cluster.app.state.db)
        .await
        .unwrap();

    let resp_b = r2_cluster
        .worker_b
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/{arch_sha}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_b.status(),
        StatusCode::NOT_FOUND,
        "node-b must be denied access to node-a's active restore archive"
    );

    let resp_a = r2_cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/{arch_sha}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_a.status(),
        StatusCode::FOUND,
        "node-a must receive 302 presigned GET for its own active restore archive"
    );

    // --- Part B: LocalFS mode (HTTP Range 206 resume via tower-http/fs ServeFile + dedupe) ---
    let fs_cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: false,
        ..ClusterOpts::default()
    })
    .await;

    let local_bytes: Vec<u8> = (0..16_384).map(|i| ((i * 3) % 247) as u8).collect();
    let local_sha = hex::encode(Sha256::digest(&local_bytes));
    let local_key = labd::artifacts::golden_key(&local_sha).unwrap();
    let src_tmp = fs_cluster
        .app
        .state
        .config
        .data_dir
        .join("seed-local.qcow2");
    std::fs::write(&src_tmp, &local_bytes).unwrap();
    fs_cluster
        .app
        .state
        .artifacts
        .put_local_file(&local_key, &src_tmp)
        .await
        .unwrap();

    labd::images::store::insert_image(
        &fs_cluster.app.state.db,
        &labd::images::store::ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "Ubuntu LocalFS Golden".into(),
                path: fs_cluster
                    .app
                    .state
                    .artifacts
                    .local_path(&local_key)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(local_bytes.len() as u64),
                sha256: Some(local_sha.clone()),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    // Directly assert tower-http/fs ServeFile answers HTTP 206 Partial Content for Range requests.
    let range_resp = fs_cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/{local_sha}"),
        )
        .header(header::RANGE, "bytes=4096-8191")
        .send()
        .await
        .unwrap();
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_resp.bytes().await.unwrap().as_ref(),
        &local_bytes[4096..8192]
    );

    // Pre-seed a `.part` prefix in node-a's cache so `ensure_artifact` exercises Range 206 resume!
    let dest_path = fs_cluster
        .worker_a
        .cache
        .artifact_path(&local_sha, "qcow2")
        .unwrap();
    let part_path = dest_path.with_extension("qcow2.part");
    std::fs::create_dir_all(part_path.parent().unwrap()).unwrap();
    std::fs::write(&part_path, &local_bytes[..4096]).unwrap();

    let (lp1, lp2) = tokio::join!(
        fs_cluster.worker_a.cache.ensure_artifact(
            &fs_cluster.worker_a.clients,
            &local_sha,
            "qcow2",
            local_bytes.len() as u64,
            &obs,
            &cancel,
        ),
        fs_cluster.worker_a.cache.ensure_artifact(
            &fs_cluster.worker_a.clients,
            &local_sha,
            "qcow2",
            local_bytes.len() as u64,
            &obs,
            &cancel,
        ),
    );
    let lp1 = lp1.expect("LocalFS pull 1 succeeded");
    let lp2 = lp2.expect("LocalFS pull 2 succeeded");
    assert_eq!(lp1, lp2);
    assert_eq!(std::fs::read(&lp1).unwrap(), local_bytes);
}

// ===========================================================================
// Scenario 5: 64 MiB multipart (R2 + 403 retry) & chunked (LocalFS HEAD resume) + TTL reaper
// ===========================================================================

#[tokio::test]
async fn loopback_ws_resumable_64mib_uploads_r2_and_localfs_plus_ttl_reaper() {
    // --- Part A: R2 presigned multipart upload with 403 re-sign retry + TTL reaper abort ---
    let r2_cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: true,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;
    let mock_s3 = r2_cluster.s3.as_ref().unwrap();
    // Inject a one-shot 403 on part 2 to prove the worker re-signs via POST .../parts and recovers!
    *mock_s3.state.inject_part_403.lock().unwrap() = Some((2, 1));

    let r2_payload: Vec<u8> = (0..(4096 * 2 + 1000))
        .map(|i| ((i * 5) % 251) as u8)
        .collect();
    let r2_sha = hex::encode(Sha256::digest(&r2_payload));
    let upload_file = r2_cluster.worker_a.hooks.work_dir.join("golden-r2.qcow2");
    std::fs::write(&upload_file, &r2_payload).unwrap();

    let grant = r2_cluster.app.state.uploads.issue_node_grant(
        "node-a",
        None,
        UploadPurpose::Golden,
        r2_payload.len() as u64 + 1024,
        time::Duration::hours(1),
        None,
    );
    let uploaded = upload_artifact(
        &r2_cluster.worker_a.clients,
        &UploadSpec::new(
            &upload_file,
            UploadPurpose::Golden,
            Uuid::parse_str(&grant.grant_id).unwrap(),
            grant.max_bytes,
        ),
        &TransferObserver::noop(),
        &CancellationToken::new(),
    )
    .await
    .expect("R2 presigned multipart upload succeeded");
    assert_eq!(uploaded.sha256, r2_sha);
    assert_eq!(uploaded.size_bytes, r2_payload.len() as u64);
    assert_eq!(
        mock_s3.state.leaked_auth_headers.load(Ordering::SeqCst),
        0,
        "UploadPart PUT must never send Bearer credentials to R2"
    );
    let stored = mock_s3
        .get_object(&labd::artifacts::golden_key(&r2_sha).unwrap())
        .await
        .expect("completed R2 object present");
    assert_eq!(stored, r2_payload);

    // TTL reaper on R2: start an upload session, backdate expires_at, reap -> AbortMultipartUpload!
    let exp_grant = r2_cluster.app.state.uploads.issue_node_grant(
        "node-a",
        None,
        UploadPurpose::Golden,
        16_384,
        time::Duration::hours(1),
        None,
    );
    let exp_sha = "b".repeat(64);
    let start_resp: lab_core::StartUploadResponse = r2_cluster
        .worker_a
        .clients
        .control_request(reqwest::Method::POST, "/api/node/artifacts/uploads")
        .json(&lab_core::StartUploadRequest {
            purpose: UploadPurpose::Golden,
            size_bytes: 8192,
            sha256: Some(exp_sha),
            grant_id: Some(Uuid::parse_str(&exp_grant.grant_id).unwrap()),
            catalog_id: None,
            pack_id: None,
            profile_id: None,
            os: None,
            file_name: None,
            name: None,
            description: None,
            required_node_labels: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    db::set_upload_session_expires_at(
        &r2_cluster.app.state.db,
        start_resp.upload_id,
        time::OffsetDateTime::now_utc() - time::Duration::minutes(5),
    )
    .await
    .unwrap();
    let report = reap_expired_uploads(&r2_cluster.app.state).await.unwrap();
    assert_eq!(report.expired_sessions, 1);
    assert_eq!(report.aborted_r2_uploads, 1);
    assert_eq!(mock_s3.state.aborted_uploads.lock().await.len(), 1);
    assert!(
        db::get_upload_session(&r2_cluster.app.state.db, start_resp.upload_id)
            .await
            .unwrap()
            .is_none()
    );

    // --- Part B: LocalFS chunked upload with mid-transfer disconnect + HEAD resume + TTL reaper ---
    let fs_cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: false,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;

    let fs_payload: Vec<u8> = (0..(4096 * 2 + 333))
        .map(|i| ((i * 11) % 253) as u8)
        .collect();
    let fs_sha = hex::encode(Sha256::digest(&fs_payload));
    let fs_grant = fs_cluster.app.state.uploads.issue_node_grant(
        "node-a",
        None,
        UploadPurpose::Golden,
        fs_payload.len() as u64 + 1024,
        time::Duration::hours(1),
        None,
    );

    // Start upload session, send chunk 1, simulate client disconnect, query HEAD Upload-Offset,
    // send chunks 2 & 3, and finalize!
    let start: lab_core::StartUploadResponse = fs_cluster
        .worker_a
        .clients
        .control_request(reqwest::Method::POST, "/api/node/artifacts/uploads")
        .json(&lab_core::StartUploadRequest {
            purpose: UploadPurpose::Golden,
            size_bytes: fs_payload.len() as u64,
            sha256: Some(fs_sha.clone()),
            grant_id: Some(Uuid::parse_str(&fs_grant.grant_id).unwrap()),
            catalog_id: None,
            pack_id: None,
            profile_id: None,
            os: None,
            file_name: None,
            name: None,
            description: None,
            required_node_labels: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start.mode, lab_core::UploadMode::Chunked);

    let chunk1 = &fs_payload[..4096];
    let p1 = fs_cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::PATCH,
            &format!("/api/node/artifacts/uploads/{}?offset=0", start.upload_id),
        )
        .header("X-Chunk-Sha256", hex::encode(Sha256::digest(chunk1)))
        .body(chunk1.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(p1.status(), StatusCode::NO_CONTENT);

    // Simulate reconnect -> HEAD returns exact committed offset 4096.
    let head = fs_cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::HEAD,
            &format!("/api/node/artifacts/uploads/{}", start.upload_id),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    let offset: usize = head
        .headers()
        .get("upload-offset")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(offset, 4096);

    // Upload remaining bytes from resumed offset.
    let mut pos = offset;
    while pos < fs_payload.len() {
        let end = (pos + 4096).min(fs_payload.len());
        let slice = &fs_payload[pos..end];
        let resp = fs_cluster
            .worker_a
            .clients
            .control_request(
                reqwest::Method::PATCH,
                &format!(
                    "/api/node/artifacts/uploads/{}?offset={pos}",
                    start.upload_id
                ),
            )
            .header("X-Chunk-Sha256", hex::encode(Sha256::digest(slice)))
            .body(slice.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        pos = end;
    }

    let complete = fs_cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::POST,
            &format!("/api/node/artifacts/uploads/{}/complete", start.upload_id),
        )
        .json(&lab_core::CompleteUploadRequest {
            sha256: fs_sha.clone(),
            parts: vec![],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(complete.status(), StatusCode::OK);
    let final_path = fs_cluster
        .app
        .state
        .artifacts
        .local_path(&labd::artifacts::golden_key(&fs_sha).unwrap())
        .unwrap();
    assert_eq!(std::fs::read(&final_path).unwrap(), fs_payload);

    // LocalFS TTL reaper: expired session unlinks `.staging/<id>.part` & releases reservation!
    let exp_fs_grant = fs_cluster.app.state.uploads.issue_node_grant(
        "node-a",
        None,
        UploadPurpose::Golden,
        16_384,
        time::Duration::hours(1),
        None,
    );
    let exp_fs: lab_core::StartUploadResponse = fs_cluster
        .worker_a
        .clients
        .control_request(reqwest::Method::POST, "/api/node/artifacts/uploads")
        .json(&lab_core::StartUploadRequest {
            purpose: UploadPurpose::Golden,
            size_bytes: 8192,
            sha256: Some("c".repeat(64)),
            grant_id: Some(Uuid::parse_str(&exp_fs_grant.grant_id).unwrap()),
            catalog_id: None,
            pack_id: None,
            profile_id: None,
            os: None,
            file_name: None,
            name: None,
            description: None,
            required_node_labels: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sess_row = db::get_upload_session(&fs_cluster.app.state.db, exp_fs.upload_id)
        .await
        .unwrap()
        .unwrap();
    let staging_part = PathBuf::from(sess_row.staging_path.unwrap());
    std::fs::write(&staging_part, b"partial-orphan-bytes").unwrap();
    assert!(staging_part.exists());

    db::set_upload_session_expires_at(
        &fs_cluster.app.state.db,
        exp_fs.upload_id,
        time::OffsetDateTime::now_utc() - time::Duration::minutes(5),
    )
    .await
    .unwrap();
    let fs_report = reap_expired_uploads(&fs_cluster.app.state).await.unwrap();
    assert_eq!(fs_report.expired_sessions, 1);
    assert_eq!(fs_report.unlinked_staging_files, 1);
    assert!(
        !staging_part.exists(),
        "reaper must unlink orphan .part file"
    );
    assert_eq!(
        fs_cluster
            .app
            .state
            .storage
            .reserved_bytes(StorageKind::Data),
        0,
        "reaper must release upfront byte reservation"
    );
}

// ===========================================================================
// Scenario 6: RpcCancel mid-flight cancellation + node offline/reconnect reconciliation
// ===========================================================================

#[tokio::test]
async fn loopback_ws_rpc_cancel_and_node_offline_reconnect_reconciliation() {
    let mut cluster = LoopbackCluster::start(ClusterOpts::default()).await;

    // 1. Mid-flight RpcCancel over real loopback WS.
    cluster
        .worker_a
        .hooks
        .block_create_until_cancel
        .store(true, Ordering::SeqCst);
    let mut req = linux("slow-cancel");
    req["node_id"] = json!("node-a");
    let (s, created) = post(&cluster.app, "/api/machines", ALICE, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job_id = created["job"]["id"].as_str().unwrap().to_owned();

    // Wait deterministically until worker_a's `create_remote` hook has actually been entered.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let notified = cluster.worker_a.hooks.create_entered.notified();
        if cluster
            .worker_a
            .hooks
            .create_entered_count
            .load(Ordering::SeqCst)
            >= 1
        {
            break;
        }
        assert!(
            tokio::time::timeout_at(deadline, notified).await.is_ok(),
            "timed out waiting for worker_a create_remote hook entry"
        );
    }
    let (s, _) = post(
        &cluster.app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let done = wait_job(&cluster.app, &job_id).await;
    assert_eq!(done.state, JobState::Cancelled);
    // Confirm the worker's CancellationToken actually fired from NodeMessage::RpcCancel!
    for _ in 0..50 {
        if cluster
            .worker_a
            .hooks
            .create_cancelled
            .load(Ordering::SeqCst)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        cluster
            .worker_a
            .hooks
            .create_cancelled
            .load(Ordering::SeqCst),
        "worker CancellationToken must fire upon NodeMessage::RpcCancel"
    );

    // 2. Create a normal VM on node-a, disconnect node-a, reconcile offline, then reconnect node-a!
    cluster
        .worker_a
        .hooks
        .block_create_until_cancel
        .store(false, Ordering::SeqCst);
    let mut normal = linux("reconcile-vm");
    normal["node_id"] = json!("node-a");
    let (s, v) = post(&cluster.app, "/api/machines", ALICE, normal).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(
        wait_job(&cluster.app, v["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let machine_id = v["machine"]["id"].as_str().unwrap().to_owned();
    let backend_ref = v["machine"]["backend_ref"].as_str().unwrap().to_owned();

    // Disconnect worker_a.
    let saved_token = cluster.worker_a.token.clone();
    cluster.worker_a.shutdown.cancel();
    wait_node_online(&cluster.app.state, "node-a", false).await;

    // Reconciler must tolerate offline node without crashing or falsely wiping state.
    let _ = labd::reconciler::reconcile_once(&cluster.app.state)
        .await
        .unwrap();

    // Reconnect a fresh NodeClient for node-a carrying the existing VM (now stopped) -> reconciler
    // updates DB state cleanly once back online!
    let replacement = spawn_live_worker(
        &cluster.base_url,
        &cluster.ws_url,
        "node-a",
        "Worker A",
        &saved_token,
        (32_768, 20_480),
        None,
    );
    replacement.provider.add_existing(
        &backend_ref,
        MachineState::Stopped,
        lab_core::Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
    );
    cluster.worker_a = replacement;
    wait_node_online(&cluster.app.state, "node-a", true).await;

    let _ = labd::reconciler::reconcile_once(&cluster.app.state)
        .await
        .unwrap();
    let (_, after) = get(&cluster.app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");
}

// ===========================================================================
// Scenario 7: GuestScriptRunner packs + UTF-8/UTF-16LE scrubbing + generalize + runbooks over WS
// ===========================================================================

#[tokio::test]
async fn loopback_ws_guest_script_runner_packs_scrub_utf16le_generalize_and_runbook() {
    // 1. Validate reference Acme Endpoint Agent pack TOML parses cleanly.
    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/endpoint-agent.pack.toml");
    let example_toml = std::fs::read_to_string(&example_path)
        .expect("read docs/examples/endpoint-agent.pack.toml");
    let parsed_example: lab_core::PackManifest =
        toml::from_str(&example_toml).expect("endpoint-agent.pack.toml parses cleanly");
    assert_eq!(parsed_example.slug, "endpoint-agent");

    let cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: false,
        use_real_library: true,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;

    // 2. Verify Bearer API token is hard-blocked (403) on /api/packs/uploads (§9.7).
    let (s, tok_resp) = post(
        &cluster.app,
        "/api/tokens",
        ALICE,
        json!({ "name": "ci-bot", "scopes": [TokenScope::Read, TokenScope::Packs, TokenScope::Vm] }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{tok_resp}");
    let bearer_token = tok_resp["secret"].as_str().unwrap().to_owned();
    let req_403 = Request::builder()
        .method("POST")
        .uri("/api/packs/uploads")
        .header(header::AUTHORIZATION, format!("Bearer {bearer_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "purpose": "pack_artifact",
                "size_bytes": 16,
                "pack_id": Uuid::new_v4(),
                "os": "linux",
                "file_name": "agent.sh",
            })
            .to_string(),
        ))
        .unwrap();
    let resp_403 = cluster.app.router.clone().oneshot(req_403).await.unwrap();
    assert_eq!(
        resp_403.status(),
        StatusCode::FORBIDDEN,
        "Bearer API tokens must be hard-blocked on /api/packs/uploads (§9.7)"
    );

    // 3. Import the real docs/examples/endpoint-agent.pack.toml manifest over HTTP!
    let import_req = Request::builder()
        .method("POST")
        .uri("/api/packs/import")
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/toml")
        .body(Body::from(example_toml))
        .unwrap();
    let import_resp = cluster
        .app
        .router
        .clone()
        .oneshot(import_req)
        .await
        .unwrap();
    let import_status = import_resp.status();
    let import_body = axum::body::to_bytes(import_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        import_status,
        StatusCode::OK,
        "pack import failed: {}",
        String::from_utf8_lossy(&import_body)
    );
    let pack_val: Value = serde_json::from_slice(&import_body).unwrap();
    let pack_id: Uuid = pack_val["id"].as_str().unwrap().parse().unwrap();

    // Create a profile binding the secret registration code.
    let secret_value = "SUPER-SECRET-TOKEN-987654321";
    let (s, prof_val) = post(
        &cluster.app,
        "/api/pack-profiles",
        ALICE,
        json!({
            "pack_id": pack_id,
            "name": "CI Profile",
            "params": { "tenant": "ci-tenant" },
            "secrets": { "reg_code": secret_value },
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{prof_val}");
    let profile_id: Uuid = prof_val["id"].as_str().unwrap().parse().unwrap();

    // Upload the Windows MSI pack installer artifact via the new resumable /api/packs/uploads/* flow!
    let art_bytes = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1DUMMY_MSI_PAYLOAD".to_vec();
    let art_sha = hex::encode(Sha256::digest(&art_bytes));
    let (s, start_up) = post(
        &cluster.app,
        "/api/packs/uploads",
        ALICE,
        json!({
            "purpose": "pack_artifact",
            "size_bytes": art_bytes.len(),
            "sha256": art_sha,
            "pack_id": pack_id,
            "os": "windows",
            "file_name": "acme-agent-setup.msi",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{start_up}");
    let up_id = start_up["upload_id"].as_str().unwrap();
    let patch_req = Request::builder()
        .method("PATCH")
        .uri(format!("/api/packs/uploads/{up_id}?offset=0"))
        .header(TEST_USER_HEADER, ALICE)
        .header("X-Chunk-Sha256", &art_sha)
        .body(Body::from(art_bytes.clone()))
        .unwrap();
    let patch_resp = cluster.app.router.clone().oneshot(patch_req).await.unwrap();
    assert_eq!(patch_resp.status(), StatusCode::NO_CONTENT);
    let (s, done_up) = post(
        &cluster.app,
        &format!("/api/packs/uploads/{up_id}/complete"),
        ALICE,
        json!({ "sha256": art_sha, "parts": [] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{done_up}");

    // Seed a standalone runbook.
    let (s, rb_val) = post(
        &cluster.app,
        "/api/runbooks",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "ci-diag",
                "name": "CI Diagnostics",
                "description": "Checks guest via remote WS",
                "os": {
                    "windows": {
                        "shell": "powershell",
                        "script": "Write-Output 'runbook-ok'",
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{rb_val}");

    // Wire worker_a's FakeProvider to answer Windows GuestScriptRunner calls (install, health,
    // hybrid log collector with UTF-8 + UTF-16LE secret files, runbook, and pre_image_generalize)!
    let installed_flag = Arc::new(AtomicBool::new(false));
    let installed_flag_bg = installed_flag.clone();
    let generalize_ran = Arc::new(AtomicBool::new(false));
    let generalize_ran_bg = generalize_ran.clone();
    let prov_for_exec = cluster.worker_a.provider.clone();
    *cluster.worker_a.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("Get-ChildItem") && script.contains("ConvertTo-Json") {
            let mut gfiles = prov_for_exec.guest_files.lock().unwrap();
            gfiles.insert(
                r"C:\Windows\Temp\stage\f-0001.bin".to_owned(),
                format!("line1 token={secret_value} ok\n").into_bytes(),
            );
            gfiles.insert(
                r"C:\Windows\Temp\stage\f-0002.bin".to_owned(),
                encode_utf16le(&format!("MSIEXEC REG={secret_value} DONE\r\n")),
            );
            return Some(ExecOutput {
                exit_code: 0,
                stdout: r#"[{"staged":"C:\\Windows\\Temp\\stage\\f-0001.bin","source":"C:\\ProgramData\\Acme\\EndpointAgent\\demo-utf8.log","size":48,"copied":48,"truncated":false,"error":null},{"staged":"C:\\Windows\\Temp\\stage\\f-0002.bin","source":"C:\\Windows\\Temp\\demo-utf16.log","size":90,"copied":90,"truncated":false,"error":null}]"#.into(),
                stderr: String::new(),
            });
        }
        // Only intercept GuestScriptRunner wrapper invocations of `script.ps1` so built-in
        // FakeProvider commands (`hostname`, `sysprep.exe /shutdown`, `icacls`) execute normally!
        if !script.contains("script.ps1") {
            return None;
        }
        let pushed_script = {
            let latest = prov_for_exec
                .pushes
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(_, p, _)| p.ends_with("script.ps1"))
                .map(|(_, p, _)| p.clone());
            latest
                .and_then(|p| prov_for_exec.guest_files.lock().unwrap().get(&p).cloned())
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default()
        };
        if pushed_script.contains("ready_for_clones") {
            generalize_ran_bg.store(true, Ordering::SeqCst);
            return Some(ExecOutput {
                exit_code: 0,
                stdout: r#"{"ready_for_clones":true,"summary":"generalized"}"#.into(),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("msiexec.exe") && pushed_script.contains("/i") {
            installed_flag_bg.store(true, Ordering::SeqCst);
            return Some(ExecOutput {
                exit_code: 0,
                stdout: format!("msiexec registered with {secret_value}\n"),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("LAB_RESULT_FILE") && installed_flag_bg.load(Ordering::SeqCst) {
            return Some(ExecOutput {
                exit_code: 0,
                stdout: r#"{"state":"installed","healthy":true,"version":"2.20.0","summary":"Running ok","checks":[{"name":"service","status":"ok","detail":"Running"}]}"#.into(),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("runbook-ok") {
            return Some(ExecOutput {
                exit_code: 0,
                stdout: "runbook-ok\n".into(),
                stderr: String::new(),
            });
        }
        // Let FakeProvider handle built-in guest commands (hostname, sysprep /shutdown, icacls, etc.).
        None
    }));

    // Create a Windows VM on remote loopback-WS worker_a.
    let vm_req = json!({
        "name": "pack-ws-vm",
        "os": "windows",
        "os_variant": "win11-24h2",
        "size": "small",
        "take_clean_snapshot": false,
        "node_id": "node-a",
    });
    let (s, vm_created) = post(&cluster.app, "/api/machines", ALICE, vm_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{vm_created}");
    assert_eq!(
        wait_job(&cluster.app, vm_created["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let machine_id = vm_created["machine"]["id"].as_str().unwrap().to_owned();

    // 4. Install pack over real loopback WS RemoteProvider!
    let install_job = act(
        &cluster.app,
        &format!("/api/machines/{machine_id}/packs/{pack_id}/install"),
        ALICE,
        json!({ "profile_id": profile_id }),
    )
    .await;
    assert_eq!(install_job.state, JobState::Succeeded, "{install_job:?}");

    // 5. Run health check over real loopback WS RemoteProvider!
    let check_job = act(
        &cluster.app,
        &format!("/api/machines/{machine_id}/packs/{pack_id}/check"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(check_job.state, JobState::Succeeded, "{check_job:?}");

    // 6. Collect hybrid logs over real loopback WS and verify UTF-8 + UTF-16LE scrubbing!
    let logs_job = act(
        &cluster.app,
        &format!("/api/machines/{machine_id}/packs/{pack_id}/logs"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(logs_job.state, JobState::Succeeded, "{logs_job:?}");

    let zip_req = Request::builder()
        .method("GET")
        .uri(format!(
            "/api/machines/{machine_id}/packs/{pack_id}/logs/{}",
            logs_job.id
        ))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::empty())
        .unwrap();
    let zip_resp = cluster.app.router.clone().oneshot(zip_req).await.unwrap();
    assert_eq!(zip_resp.status(), StatusCode::OK);
    let zip_bytes = axum::body::to_bytes(zip_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let mut saw_utf8 = false;
    let mut saw_utf16 = false;
    let utf16_secret = encode_utf16le(secret_value);
    let utf16_redacted = encode_utf16le("<redacted>");
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        assert!(
            !buf.windows(secret_value.len())
                .any(|w| w == secret_value.as_bytes()),
            "UTF-8 secret leaked in zip entry {name}"
        );
        assert!(
            !buf.windows(utf16_secret.len())
                .any(|w| w == utf16_secret.as_slice()),
            "UTF-16LE secret leaked in zip entry {name}"
        );
        if name.contains("demo-utf8.log") {
            let text = String::from_utf8_lossy(&buf);
            assert!(
                text.contains("<redacted>"),
                "expected scrubbed UTF-8 log: {text}"
            );
            saw_utf8 = true;
        }
        if name.contains("demo-utf16.log") {
            assert!(
                buf.windows(utf16_redacted.len())
                    .any(|w| w == utf16_redacted.as_slice()),
                "expected UTF-16LE <redacted> marker in {name}"
            );
            saw_utf16 = true;
        }
    }
    assert!(
        saw_utf8 && saw_utf16,
        "expected both UTF-8 and UTF-16LE logs in zip"
    );

    // 7. Run standalone runbook over real loopback WS RemoteProvider!
    let rb_job = act(
        &cluster.app,
        &format!("/api/machines/{machine_id}/runbooks/ci-diag/run"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(rb_job.state, JobState::Succeeded, "{rb_job:?}");

    // 8. Run distributed MakeImage over real loopback WS (exercises pre_image_generalize + FlattenAndUpload)!
    let (s, mk_resp) = post(
        &cluster.app,
        &format!("/api/machines/{machine_id}/make-image"),
        ALICE,
        json!({ "name": "Baked Demo Golden", "description": "from loopback ws" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{mk_resp}");
    let mk_job = wait_job(&cluster.app, mk_resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(mk_job.state, JobState::Succeeded, "{mk_job:?}");
    assert_eq!(
        cluster.worker_a.hooks.flatten_calls.load(Ordering::SeqCst),
        1,
        "distributed MakeImage must invoke remote FlattenAndUpload over WS"
    );
    // Verify the pre_image_generalize script was pushed to the guest before sysprep/generalize!
    let pushed_generalize = cluster
        .worker_a
        .provider
        .pushes
        .lock()
        .unwrap()
        .iter()
        .any(|(_, path, _)| path.contains("testlab-"));
    assert!(
        pushed_generalize || generalize_ran.load(Ordering::SeqCst),
        "pre_image_generalize must execute on the remote WS worker"
    );
}

// ===========================================================================
// Scenario 8: R2 browser uploads without upfront sha256 + direct pack PUT replication
// ===========================================================================

#[tokio::test]
async fn loopback_ws_r2_browser_uploads_without_upfront_sha256_and_direct_pack_put_replication() {
    let cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: true,
        use_real_library: true,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;
    let mock_s3 = cluster.s3.as_ref().unwrap();
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Browser-style R2 ISO upload omitting `sha256` on StartUploadRequest -> uploads to
    // `library/uploads/<uuid>.iso` and server-side CopyObjects to `library/sha256/<hex>.iso`.
    let iso_payload: Vec<u8> = (0..(4096 + 777)).map(|i| ((i * 13) % 251) as u8).collect();
    let iso_sha = hex::encode(Sha256::digest(&iso_payload));
    let (s, start_iso) = post(
        &cluster.app,
        "/api/images/uploads",
        ALICE,
        json!({
            "purpose": "iso",
            "size_bytes": iso_payload.len(),
            "catalog_id": "win11-24h2",
            "file_name": "win11.iso",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{start_iso}");
    let iso_up_id = start_iso["upload_id"].as_str().unwrap();
    let (s, signed) = post(
        &cluster.app,
        &format!("/api/images/uploads/{iso_up_id}/parts"),
        ALICE,
        json!({ "part_numbers": [1, 2] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{signed}");
    let mut parts = Vec::new();
    for p in signed["parts"].as_array().unwrap() {
        let num = p["part_number"].as_u64().unwrap() as usize;
        let url = p["url"].as_str().unwrap();
        let start = (num - 1) * 4096;
        let end = (start + 4096).min(iso_payload.len());
        let resp = http
            .put(url)
            .body(iso_payload[start..end].to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers()[header::ETAG].to_str().unwrap().to_owned();
        parts.push(json!({ "part_number": num, "etag": etag }));
    }
    let (s, iso_done) = post(
        &cluster.app,
        &format!("/api/images/uploads/{iso_up_id}/complete"),
        ALICE,
        json!({ "sha256": iso_sha, "parts": parts }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{iso_done}");
    let canonical_iso_key = labd::artifacts::iso_key(&iso_sha).unwrap();
    assert_eq!(iso_done["path"], canonical_iso_key);
    assert_eq!(
        mock_s3.get_object(&canonical_iso_key).await.as_deref(),
        Some(iso_payload.as_slice())
    );
    // Worker download redirects 302 to the canonical R2 key.
    let dl_iso = cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/{iso_sha}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(dl_iso.status(), StatusCode::FOUND);

    // 2. Verify a >= 5 GiB browser ISO retained under `library/uploads/<id>.iso` in `images.path`
    // is honored by BOTH `GET /api/node/artifacts/{sha256}` AND `DELETE /api/images/{id}`!
    let big_bytes = b"simulated-large-iso-over-5gib".to_vec();
    let big_sha = hex::encode(Sha256::digest(&big_bytes));
    let big_key = format!("library/uploads/{}.iso", Uuid::new_v4());
    mock_s3.put_object(&big_key, big_bytes.clone()).await;
    let big_id = Uuid::new_v4();
    labd::images::store::insert_image(
        &cluster.app.state.db,
        &labd::images::store::ImageRecord {
            image: Image {
                id: big_id,
                catalog_id: "win11-24h2".into(),
                kind: ImageKind::Iso,
                name: "Large Browser ISO".into(),
                path: big_key.clone(),
                state: ImageState::Ready,
                size_bytes: Some(big_bytes.len() as u64),
                sha256: Some(big_sha.clone()),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    let dl_big = cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/{big_sha}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(dl_big.status(), StatusCode::FOUND);
    assert!(
        dl_big.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .contains(&big_key),
        "302 Location must use recorded R2 key {big_key}"
    );
    let (s, _) = call(
        &cluster.app,
        "DELETE",
        &format!("/api/images/{big_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(
        mock_s3.get_object(&big_key).await.is_none(),
        "deleting image must remove recorded R2 key {big_key}"
    );

    // 3. Browser-style R2 pack artifact upload omitting `sha256` on StartUploadRequest ->
    // `packs/pending/<uuid>` copied to canonical `packs/sha256/<hex>` + pending deleted!
    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/endpoint-agent.pack.toml");
    let example_toml = std::fs::read_to_string(&example_path).unwrap();
    let import_req = Request::builder()
        .method("POST")
        .uri("/api/packs/import")
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/toml")
        .body(Body::from(example_toml))
        .unwrap();
    let import_resp = cluster
        .app
        .router
        .clone()
        .oneshot(import_req)
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let pack_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(import_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pack_id = pack_val["id"].as_str().unwrap();

    let mut pack_bytes = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1".to_vec();
    pack_bytes.resize(5000, 0x42);
    let pack_sha = hex::encode(Sha256::digest(&pack_bytes));
    let (s, start_pack) = post(
        &cluster.app,
        "/api/packs/uploads",
        ALICE,
        json!({
            "purpose": "pack_artifact",
            "size_bytes": pack_bytes.len(),
            "pack_id": pack_id,
            "os": "windows",
            "file_name": "acme-agent-setup.msi",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{start_pack}");
    let pack_up_id = start_pack["upload_id"].as_str().unwrap();
    let (s, signed_p) = post(
        &cluster.app,
        &format!("/api/packs/uploads/{pack_up_id}/parts"),
        ALICE,
        json!({ "part_numbers": [1, 2] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{signed_p}");
    let mut pack_parts = Vec::new();
    for p in signed_p["parts"].as_array().unwrap() {
        let num = p["part_number"].as_u64().unwrap() as usize;
        let url = p["url"].as_str().unwrap();
        let start = (num - 1) * 4096;
        let end = (start + 4096).min(pack_bytes.len());
        let resp = http
            .put(url)
            .body(pack_bytes[start..end].to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers()[header::ETAG].to_str().unwrap().to_owned();
        pack_parts.push(json!({ "part_number": num, "etag": etag }));
    }
    let (s, pack_done) = post(
        &cluster.app,
        &format!("/api/packs/uploads/{pack_up_id}/complete"),
        ALICE,
        json!({ "sha256": pack_sha, "parts": pack_parts }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{pack_done}");
    let canonical_pack_key = labd::artifacts::pack_key(&pack_sha).unwrap();
    assert_eq!(
        mock_s3.get_object(&canonical_pack_key).await.as_deref(),
        Some(pack_bytes.as_slice())
    );
    assert!(
        mock_s3
            .state
            .objects
            .lock()
            .await
            .keys()
            .all(|k| !k.starts_with("packs/pending/")),
        "pending pack key must be deleted after server-side copy"
    );

    // 4. Direct PUT `/api/packs/{id}/artifacts/linux` in R2 mode replicates to R2 and serves 302!
    let direct_bytes = b"#!/bin/sh\necho replicated-to-r2\n".to_vec();
    let direct_sha = hex::encode(Sha256::digest(&direct_bytes));
    let put_req = Request::builder()
        .method("PUT")
        .uri(format!(
            "/api/packs/{pack_id}/artifacts/linux?file_name=install.sh"
        ))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::from(direct_bytes.clone()))
        .unwrap();
    let put_resp = cluster.app.router.clone().oneshot(put_req).await.unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let direct_key = labd::artifacts::pack_key(&direct_sha).unwrap();
    assert_eq!(
        mock_s3.get_object(&direct_key).await.as_deref(),
        Some(direct_bytes.as_slice()),
        "direct PUT pack artifact must replicate to R2"
    );
    let dl_pack = cluster
        .worker_a
        .clients
        .control_request(
            reqwest::Method::GET,
            &format!("/api/node/artifacts/pack/{direct_sha}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        dl_pack.status(),
        StatusCode::FOUND,
        "worker pack download must 302 to R2 after direct PUT"
    );
}

#[tokio::test]
async fn concurrent_same_offset_localfs_patch_and_double_complete_guard() {
    let cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: false,
        use_real_library: true,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;

    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/endpoint-agent.pack.toml");
    let example_toml = std::fs::read_to_string(&example_path).unwrap();
    let import_req = Request::builder()
        .method("POST")
        .uri("/api/packs/import")
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/toml")
        .body(Body::from(example_toml))
        .unwrap();
    let import_resp = cluster
        .app
        .router
        .clone()
        .oneshot(import_req)
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let pack_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(import_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pack_id = pack_val["id"].as_str().unwrap();

    // Two distinct 4096-byte first chunks (both start with valid MSI OLE magic) and a second 4096-byte chunk.
    let mut chunk0_a = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1".to_vec();
    chunk0_a.resize(4096, 0xAA);
    let mut chunk0_b = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1".to_vec();
    chunk0_b.resize(4096, 0xBB);
    let chunk1 = vec![0x55u8; 4096];

    let (s, start) = post(
        &cluster.app,
        "/api/packs/uploads",
        ALICE,
        json!({
            "purpose": "pack_artifact",
            "size_bytes": 8192,
            "pack_id": pack_id,
            "os": "windows",
            "file_name": "race-test.msi",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{start}");
    let up_id = start["upload_id"].as_str().unwrap().to_owned();

    // Fire two concurrent PATCHes at offset=0 with different payloads.
    let req_a = Request::builder()
        .method("PATCH")
        .uri(format!("/api/packs/uploads/{up_id}?offset=0"))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::from(chunk0_a.clone()))
        .unwrap();
    let req_b = Request::builder()
        .method("PATCH")
        .uri(format!("/api/packs/uploads/{up_id}?offset=0"))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::from(chunk0_b.clone()))
        .unwrap();
    let (resp_a, resp_b) = tokio::join!(
        cluster.app.router.clone().oneshot(req_a),
        cluster.app.router.clone().oneshot(req_b),
    );
    let resp_a = resp_a.unwrap();
    let resp_b = resp_b.unwrap();
    let (winner_chunk, loser_resp) = match (resp_a.status(), resp_b.status()) {
        (StatusCode::NO_CONTENT, StatusCode::CONFLICT) => (&chunk0_a, resp_b),
        (StatusCode::CONFLICT, StatusCode::NO_CONTENT) => (&chunk0_b, resp_a),
        other => panic!("expected one 204 No Content and one 409 Conflict, got {other:?}"),
    };
    assert_eq!(
        loser_resp
            .headers()
            .get("upload-offset")
            .and_then(|v| v.to_str().ok()),
        Some("4096"),
        "409 Conflict must advertise current Upload-Offset"
    );

    // Upload the second chunk at offset=4096.
    let req_c1 = Request::builder()
        .method("PATCH")
        .uri(format!("/api/packs/uploads/{up_id}?offset=4096"))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::from(chunk1.clone()))
        .unwrap();
    let resp_c1 = cluster.app.router.clone().oneshot(req_c1).await.unwrap();
    assert_eq!(resp_c1.status(), StatusCode::NO_CONTENT);

    // Exact SHA-256 must match winner_chunk || chunk1 (no corruption from the losing PATCH).
    let mut expected_bytes = Vec::with_capacity(8192);
    expected_bytes.extend_from_slice(winner_chunk);
    expected_bytes.extend_from_slice(&chunk1);
    let expected_sha = hex::encode(Sha256::digest(&expected_bytes));

    // Fire two concurrent /complete calls to verify double-complete guard.
    let complete_body = json!({ "sha256": expected_sha, "parts": [] }).to_string();
    let comp_a = Request::builder()
        .method("POST")
        .uri(format!("/api/packs/uploads/{up_id}/complete"))
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(complete_body.clone()))
        .unwrap();
    let comp_b = Request::builder()
        .method("POST")
        .uri(format!("/api/packs/uploads/{up_id}/complete"))
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(complete_body))
        .unwrap();
    let (ca, cb) = tokio::join!(
        cluster.app.router.clone().oneshot(comp_a),
        cluster.app.router.clone().oneshot(comp_b),
    );
    let statuses = [ca.unwrap().status(), cb.unwrap().status()];
    assert_eq!(
        statuses.iter().filter(|&&s| s == StatusCode::OK).count(),
        1,
        "exactly one /complete must succeed, got {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&s| s == StatusCode::CONFLICT || s == StatusCode::NOT_FOUND)
            .count(),
        1,
        "duplicate /complete must fail with 409 or 404, got {statuses:?}"
    );

    let on_disk = std::fs::read(labd::packs::artifact_blob_path(
        &cluster.app.state.config.data_dir,
        &expected_sha,
    ))
    .unwrap();
    assert_eq!(on_disk, expected_bytes);
}

#[tokio::test]
async fn r2_uploaded_pack_create_install_and_image_register_upload() {
    let cluster = LoopbackCluster::start(ClusterOpts {
        use_r2: true,
        use_real_library: true,
        part_size_bytes: Some(4096),
        ..ClusterOpts::default()
    })
    .await;
    let mock_s3 = cluster.s3.as_ref().unwrap();

    // Seed a ready Linux golden image in R2 so machine creation can run on worker_a.
    let golden_bytes = b"QFI\xfb\x00\x00\x00\x03mock-r2-golden".to_vec();
    let golden_sha = hex::encode(Sha256::digest(&golden_bytes));
    let golden_key = labd::artifacts::golden_key(&golden_sha).unwrap();
    mock_s3.put_object(&golden_key, golden_bytes.clone()).await;
    let img_rec = labd::images::store::ImageRecord {
        image: lab_core::Image {
            id: Uuid::new_v4(),
            catalog_id: "ubuntu-24.04-server".into(),
            kind: lab_core::ImageKind::Golden,
            name: "Ubuntu 24.04 Server".into(),
            path: golden_key,
            state: lab_core::ImageState::Ready,
            size_bytes: Some(golden_bytes.len() as u64),
            sha256: Some(golden_sha),
            managed: true,
            used_by: 0,
            used_by_names: vec![],
            job_id: None,
            error: None,
            created_at: db::now(),
            custom: None,
            custom_iso: None,
            baked_packs: Vec::new(),
            required_node_labels: Vec::new(),
        },
        source_url: None,
        built_from: None,
    };
    labd::images::store::insert_image(&cluster.app.state.db, &img_rec)
        .await
        .unwrap();

    // 1. Create a pack requiring an uploaded Linux artifact.
    let pack_toml = r#"
schema_version = 1
slug = "r2-upload-pack"
name = "R2 Upload Pack"
description = "Tests R2 uploaded pack create & install"
category = "ops"

[os.linux]
mode = "automatic"
shell = "sh"

[os.linux.artifact]
default_source = "upload"
magic_check = "none"

[os.linux.install]
needs_artifact = true
script = "echo installed"
"#;
    let import_req = Request::builder()
        .method("POST")
        .uri("/api/packs/import")
        .header(TEST_USER_HEADER, ALICE)
        .header(header::CONTENT_TYPE, "application/toml")
        .body(Body::from(pack_toml))
        .unwrap();
    let import_resp = cluster
        .app
        .router
        .clone()
        .oneshot(import_req)
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let pack_val: Value = serde_json::from_slice(
        &axum::body::to_bytes(import_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let pack_id = pack_val["id"].as_str().unwrap();

    // Upload pack artifact via direct PUT (replicates to R2 and deletes local blob).
    let art_bytes = b"#!/bin/sh\necho r2-pack-blob\n".to_vec();
    let art_sha = hex::encode(Sha256::digest(&art_bytes));
    let put_req = Request::builder()
        .method("PUT")
        .uri(format!(
            "/api/packs/{pack_id}/artifacts/linux?file_name=install.sh"
        ))
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::from(art_bytes.clone()))
        .unwrap();
    let put_resp = cluster.app.router.clone().oneshot(put_req).await.unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let local_blob = labd::packs::artifact_blob_path(&cluster.app.state.config.data_dir, &art_sha);
    assert!(
        !local_blob.exists(),
        "replicate_pack_blob_to_r2 removes local blob in R2 mode"
    );
    assert_eq!(
        mock_s3
            .get_object(&labd::artifacts::pack_key(&art_sha).unwrap())
            .await
            .as_deref(),
        Some(art_bytes.as_slice())
    );

    // 2. Creating a machine WITH this uploaded pack in R2 mode must succeed (not 400).
    let (s, created) = post(
        &cluster.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "r2-pack-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "packs": [{ "pack_id": pack_id }]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let create_job = wait_job(&cluster.app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(create_job.state, JobState::Succeeded, "{create_job:?}");
    let machine_id = created["machine"]["id"].as_str().unwrap();

    // Remove any locally materialized cache file to ensure install check queries R2 head().
    let _ = std::fs::remove_file(&local_blob);
    assert!(!local_blob.exists());

    // 3. Installing the uploaded pack on the running machine in R2 mode must also succeed (not 400).
    let (s, inst) = post(
        &cluster.app,
        &format!("/api/machines/{machine_id}/packs/{pack_id}/install"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{inst}");
    let inst_job = wait_job(&cluster.app, inst["id"].as_str().unwrap()).await;
    assert_eq!(inst_job.state, JobState::Succeeded, "{inst_job:?}");

    // 4. ImageLibrary::register() in R2 mode uploads the host ISO to R2 without deleting the
    //    source file, and stores the object key in `images.path`.
    let src_dir = tempfile::tempdir().unwrap();
    let src_iso = src_dir.path().join("host-win11.iso");
    let iso_bytes = b"mock-iso-image-payload-for-r2-register".to_vec();
    let iso_sha = hex::encode(Sha256::digest(&iso_bytes));
    std::fs::write(&src_iso, &iso_bytes).unwrap();

    let (s, reg_resp) = post(
        &cluster.app,
        "/api/images/register",
        ALICE,
        json!({
            "catalog_id": "win11-24h2",
            "path": src_iso.to_str().unwrap(),
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{reg_resp}");
    let reg_done = wait_job(&cluster.app, reg_resp["id"].as_str().unwrap()).await;
    assert_eq!(reg_done.state, JobState::Succeeded, "{reg_done:?}");

    let expected_iso_key = labd::artifacts::iso_key(&iso_sha).unwrap();
    assert!(
        cluster
            .app
            .state
            .artifacts
            .head(&expected_iso_key)
            .await
            .unwrap()
            .is_some(),
        "registered ISO must be uploaded to R2"
    );
    assert_eq!(
        mock_s3.get_object(&expected_iso_key).await.as_deref(),
        Some(iso_bytes.as_slice())
    );
    assert!(
        src_iso.is_file(),
        "register() must not delete the user's original host ISO file"
    );
    let ready_iso = labd::images::store::list_images(&cluster.app.state.db)
        .await
        .unwrap()
        .into_iter()
        .find(|i| {
            i.image.catalog_id == "win11-24h2"
                && i.image.kind == lab_core::ImageKind::Iso
                && i.image.state == lab_core::ImageState::Ready
        })
        .expect("registered ISO record");
    assert_eq!(ready_iso.image.path, expected_iso_key);
}
