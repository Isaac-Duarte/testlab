use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use lab_node_proto::WelcomeInfo;
use lab_node_proto::fsutil::part_path_for;
use lab_node_proto::protocol::DEFAULT_ARTIFACT_CHUNK_BYTES;
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::*;

struct TestServer {
    base: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_router(app: Router) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TestServer { base, handle }
}

fn parse_range_start(headers: &HeaderMap) -> usize {
    headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.strip_suffix('-'))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn fast_clients(base: &str, tok: &str, r2_origin: Option<&str>) -> ArtifactHttpClients {
    let mut cfg = ArtifactClientConfig::new(base, tok);
    if let Some(orig) = r2_origin {
        cfg.welcome_storage_origin = Some(orig.to_owned());
        cfg.allow_storage_origin = Some(orig.to_owned());
    }
    cfg.retry_min_delay = Duration::from_millis(1);
    cfg.retry_max_delay = Duration::from_millis(5);
    ArtifactHttpClients::new(cfg).unwrap()
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "eviction callback signature requires LabResult"
)]
fn no_refs() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> {
    Ok((HashSet::new(), HashSet::new()))
}

fn refs_with(path: PathBuf) -> impl Fn() -> LabResult<(HashSet<PathBuf>, HashSet<String>)> {
    move || Ok((HashSet::from([path.clone()]), HashSet::new()))
}

#[derive(Clone)]
struct MockR2State {
    payload: Arc<Vec<u8>>,
    expected_sha: String,
    r2_base: String,
    control_hits: Arc<AtomicUsize>,
    object_hits: Arc<AtomicUsize>,
    saw_auth_on_object: Arc<AtomicUsize>,
    fail_first_with_403: Arc<AtomicUsize>,
    truncate_first_bytes: Arc<AtomicUsize>,
}

async fn ctrl_redirect_handler(
    State(st): State<MockR2State>,
    AxumPath(sha): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    assert_eq!(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer labnode_test_secret"),
    );
    assert_eq!(sha, st.expected_sha);
    let hit = st.control_hits.fetch_add(1, Ordering::SeqCst);
    let loc = format!("{}/bucket/goldens/{sha}?sig=v{hit}", st.r2_base);
    (AxumStatus::FOUND, [(header::LOCATION, loc)]).into_response()
}

async fn r2_object_handler(State(st): State<MockR2State>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::AUTHORIZATION) {
        st.saw_auth_on_object.fetch_add(1, Ordering::SeqCst);
    }
    let hit = st.object_hits.fetch_add(1, Ordering::SeqCst);
    let start = parse_range_start(&headers);
    if st.fail_first_with_403.load(Ordering::SeqCst) > 0 && hit == 1 {
        st.fail_first_with_403.store(0, Ordering::SeqCst);
        return AxumStatus::FORBIDDEN.into_response();
    }

    let total = st.payload.len();
    let mut slice = st.payload[start..].to_vec();
    let trunc = st.truncate_first_bytes.swap(0, Ordering::SeqCst);
    if trunc > 0 && start == 0 {
        slice.truncate(trunc);
    }
    if start > 0 {
        let cr = format!("bytes {start}-{}/{total}", start + slice.len() - 1);
        (
            AxumStatus::PARTIAL_CONTENT,
            [(header::CONTENT_RANGE, cr)],
            slice,
        )
            .into_response()
    } else {
        (AxumStatus::OK, slice).into_response()
    }
}

#[tokio::test]
async fn r2_302_presigned_range_resume_no_bearer_leak_and_single_flight() {
    let payload = vec![0x5Au8; 64 * 1024];
    let sha = hex::encode(Sha256::digest(&payload));

    let r2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r2_origin = format!("http://{}", r2_listener.local_addr().unwrap());

    let st = MockR2State {
        payload: Arc::new(payload.clone()),
        expected_sha: sha.clone(),
        r2_base: r2_origin.clone(),
        control_hits: Arc::new(AtomicUsize::new(0)),
        object_hits: Arc::new(AtomicUsize::new(0)),
        saw_auth_on_object: Arc::new(AtomicUsize::new(0)),
        fail_first_with_403: Arc::new(AtomicUsize::new(1)),
        truncate_first_bytes: Arc::new(AtomicUsize::new(20 * 1024)),
    };
    let _r2_srv = TestServer {
        base: r2_origin.clone(),
        handle: tokio::spawn({
            let app = Router::new()
                .route("/bucket/goldens/{sha}", get(r2_object_handler))
                .with_state(st.clone());
            async move {
                let _ = axum::serve(r2_listener, app).await;
            }
        }),
    };
    let ctrl = spawn_router(
        Router::new()
            .route("/api/node/artifacts/{sha}", get(ctrl_redirect_handler))
            .with_state(st.clone()),
    )
    .await;

    let clients = Arc::new(fast_clients(
        &ctrl.base,
        "labnode_test_secret",
        Some(&r2_origin),
    ));
    let tmp = tempfile::tempdir().unwrap();
    let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
    let cancel = CancellationToken::new();

    let tasks: Vec<_> = (0..4)
        .map(|_| {
            let (c, cl, s, tok, len) = (
                cache.clone(),
                clients.clone(),
                sha.clone(),
                cancel.clone(),
                payload.len() as u64,
            );
            tokio::spawn(async move {
                c.ensure_artifact(&cl, &s, "qcow2", len, &TransferObserver::noop(), &tok)
                    .await
            })
        })
        .collect();

    let mut paths = Vec::new();
    for t in tasks {
        paths.push(t.await.unwrap().unwrap());
    }
    for p in &paths {
        assert_eq!(p, &paths[0]);
        assert_eq!(std::fs::read(p).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(p).unwrap().permissions().mode() & 0o777,
                0o444
            );
        }
    }

    assert_eq!(st.saw_auth_on_object.load(Ordering::SeqCst), 0);
    assert_eq!(st.control_hits.load(Ordering::SeqCst), 3);
    assert_eq!(st.object_hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn r2_origin_pin_rejects_mismatched_redirect() {
    let payload = b"secret-bytes".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));

    let ctrl = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async {
            (
                AxumStatus::FOUND,
                [(header::LOCATION, "https://evil.example.com/bucket/obj")],
            )
        }),
    ))
    .await;

    let mut cfg = ArtifactClientConfig::new(&ctrl.base, "labnode_test_secret");
    cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
    let clients = ArtifactHttpClients::new(cfg).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let err = cache
        .ensure_artifact(
            &clients,
            &sha,
            "qcow2",
            payload.len() as u64,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "forbidden");
}

#[tokio::test]
async fn localfs_206_range_resume_works_directly_on_control_client() {
    let payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
    let sha = hex::encode(Sha256::digest(&payload));
    let hits = Arc::new(AtomicUsize::new(0));

    let ctrl = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get({
            let (p, h) = (Arc::new(payload.clone()), hits.clone());
            move |headers: HeaderMap| {
                let (p, h) = (p.clone(), h.clone());
                async move {
                    if h.fetch_add(1, Ordering::SeqCst) == 0 {
                        (AxumStatus::OK, p[..16_000].to_vec()).into_response()
                    } else {
                        let start = parse_range_start(&headers);
                        assert_eq!(start, 16_000);
                        let cr = format!("bytes {start}-{}/{}", p.len() - 1, p.len());
                        (
                            AxumStatus::PARTIAL_CONTENT,
                            [(header::CONTENT_RANGE, cr)],
                            p[start..].to_vec(),
                        )
                            .into_response()
                    }
                }
            }
        }),
    ))
    .await;

    let clients = fast_clients(&ctrl.base, "labnode_localfs_token", None);
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let path = cache
        .ensure_artifact(
            &clients,
            &sha,
            "iso",
            payload.len() as u64,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), payload);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn install_local_file_sparse_copy_and_symlink_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local-goldens");
    std::fs::create_dir_all(&local_dir).unwrap();

    let mut sparse_data = vec![0u8; 4096 + 1024 * 1024 + 4096];
    sparse_data[..4096].fill(0xAA);
    sparse_data[4096 + 1024 * 1024..].fill(0xBB);
    let sha = hex::encode(Sha256::digest(&sparse_data));

    let src_path = local_dir.join(format!("{sha}.qcow2"));
    {
        use std::io::Seek as _;
        let mut f = File::create(&src_path).unwrap();
        f.write_all(&[0xAA; 4096]).unwrap();
        f.seek(io::SeekFrom::Start(4096 + 1024 * 1024)).unwrap();
        f.write_all(&[0xBB; 4096]).unwrap();
    }
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path().join("node-data")));
    let (cached, _) = cache
        .install_local_file(&src_path, &sha, "qcow2", &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        !std::fs::symlink_metadata(&cached)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&cached).unwrap(), sparse_data);

    #[cfg(unix)]
    {
        let target = tmp.path().join("outside.qcow2");
        std::fs::write(&target, b"symlink-target").unwrap();
        let sym_sha = hex::encode(Sha256::digest(b"symlink-target"));
        let sym_path = local_dir.join(format!("{sym_sha}.qcow2"));
        std::os::unix::fs::symlink(&target, &sym_path).unwrap();

        let err = cache
            .install_local_file(&sym_path, &sym_sha, "qcow2", &CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "forbidden");
        assert!(err.to_string().contains("symlink"), "{err}");
    }
}

#[tokio::test]
async fn safe_lru_eviction_skips_referenced_backing_files_and_busy_locks() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();

    let shas = ["1", "2", "3", "4"].map(|c| c.repeat(64));
    let paths: Vec<_> = shas
        .iter()
        .map(|s| cache.artifact_path(s, "qcow2").unwrap())
        .collect();
    let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (idx, p) in paths.iter().enumerate() {
        let mut f = File::create(p).unwrap();
        f.write_all(&vec![idx as u8; 1024]).unwrap();
        f.set_modified(base_time + Duration::from_secs(idx as u64 * 100))
            .unwrap();
    }

    let _busy_guard = cache.lock_sha256(&shas[1]).await.unwrap();
    let report = cache
        .evict_lru(3072, refs_with(paths[0].clone()))
        .await
        .unwrap();

    assert_eq!(report.skipped_referenced, 1);
    assert_eq!(report.skipped_busy, 1);
    assert_eq!(report.evicted_files, vec![paths[2].clone()]);
    assert_eq!(report.freed_bytes, 1024);
    assert_eq!(report.remaining_bytes, 3072);
    assert!(paths[0].exists() && paths[1].exists() && !paths[2].exists() && paths[3].exists());
}

#[tokio::test]
async fn targeted_evict_sha256_evicts_unreferenced_skips_in_use_or_busy_and_handles_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();

    let (sha_evict, sha_ref, sha_busy, sha_missing) = (
        "a".repeat(64),
        "b".repeat(64),
        "c".repeat(64),
        "d".repeat(64),
    );
    let p_evict = cache.artifact_path(&sha_evict, "qcow2").unwrap();
    let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
    let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
    for p in [&p_evict, &p_ref, &p_busy] {
        std::fs::write(p, [7u8; 2048]).unwrap();
    }

    let res = cache
        .evict_sha256(&sha_evict.to_uppercase(), no_refs)
        .await
        .unwrap();
    assert!(res.absent_after() && !p_evict.exists());
    assert_eq!(res.evicted_files, vec![p_evict]);
    assert_eq!(res.freed_bytes, 2048);

    let res_ref = cache
        .evict_sha256(&sha_ref, refs_with(p_ref.clone()))
        .await
        .unwrap();
    assert!(
        !res_ref.absent_after() && res_ref.skipped_referenced && res_ref.evicted_files.is_empty()
    );
    assert!(p_ref.exists());

    let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();
    let res_busy = cache.evict_sha256(&sha_busy, no_refs).await.unwrap();
    assert!(!res_busy.absent_after() && res_busy.skipped_busy && p_busy.exists());

    let res_missing = cache.evict_sha256(&sha_missing, no_refs).await.unwrap();
    assert!(res_missing.absent_after() && res_missing.evicted_files.is_empty());
    assert_eq!(res_missing.freed_bytes, 0);

    assert!(cache.evict_sha256("../escape", no_refs).await.is_err());
}

#[tokio::test]
async fn pack_artifact_cache_pull_and_lru_eviction() {
    let (p1, p2) = (b"pack-installer-v1".to_vec(), b"pack-installer-v2".to_vec());
    let (sha1, sha2) = (
        hex::encode(Sha256::digest(&p1)),
        hex::encode(Sha256::digest(&p2)),
    );
    let map = Arc::new(HashMap::from([
        (sha1.clone(), p1.clone()),
        (sha2.clone(), p2.clone()),
    ]));
    let srv = spawn_router(Router::new().route(
        "/api/node/artifacts/pack/{sha}",
        get(move |AxumPath(sha): AxumPath<String>| {
            let m = map.clone();
            async move {
                match m.get(&sha) {
                    Some(bytes) => (AxumStatus::OK, bytes.clone()).into_response(),
                    None => AxumStatus::NOT_FOUND.into_response(),
                }
            }
        }),
    ))
    .await;

    let clients = fast_clients(&srv.base, "labnode_pack_tok", None);
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let cancel = CancellationToken::new();

    let f1 = cache
        .ensure_pack_artifact(
            &clients,
            &sha1,
            p1.len() as u64,
            &TransferObserver::noop(),
            &cancel,
        )
        .await
        .unwrap();
    let f2 = cache
        .ensure_pack_artifact(
            &clients,
            &sha2,
            p2.len() as u64,
            &TransferObserver::noop(),
            &cancel,
        )
        .await
        .unwrap();

    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::open(&f1).unwrap().set_modified(t0).unwrap();
    File::open(&f2)
        .unwrap()
        .set_modified(t0 + Duration::from_secs(60))
        .unwrap();

    let rep = cache.evict_pack_cache_lru(p2.len() as u64).await.unwrap();
    assert_eq!(rep.evicted_files, vec![f1.clone()]);
    assert!(!f1.exists() && f2.exists());
}

#[tokio::test]
async fn sha256_mismatch_discards_part_and_fails() {
    let srv = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async { (AxumStatus::OK, b"corrupted-payload".to_vec()) }),
    ))
    .await;
    let clients = fast_clients(&srv.base, "labnode_tok", None);
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let want_sha = hex::encode(Sha256::digest(b"expected-payload"));

    let err = cache
        .ensure_artifact(
            &clients,
            &want_sha,
            "qcow2",
            17,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    let dest = cache.artifact_path(&want_sha, "qcow2").unwrap();
    assert!(!dest.exists() && !part_path_for(&dest).exists());
}

#[test]
fn dual_client_ssrf_rejects_private_origin_without_opt_in_and_insecure_control() {
    assert!(
        ArtifactHttpClients::new(ArtifactClientConfig::new("http://192.168.1.10:7610", "tok"))
            .is_err()
    );

    for (welcome, probe) in [
        (
            "https://169.254.169.254",
            "https://169.254.169.254/latest/meta-data/",
        ),
        (
            "http://acct.r2.cloudflarestorage.com",
            "http://acct.r2.cloudflarestorage.com/bucket/key",
        ),
    ] {
        let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
        cfg.welcome_storage_origin = Some(welcome.into());
        let clients = ArtifactHttpClients::new(cfg).unwrap();
        assert!(clients.validate_object_url(probe).is_err(), "{probe}");
    }
}

#[tokio::test]
async fn safe_dns_resolver_remains_active_for_non_matching_origins_when_allow_origin_set() {
    let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
    cfg.allow_storage_origin = Some("http://10.0.0.5:9000".into());
    cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
    let clients = ArtifactHttpClients::new(cfg).unwrap();

    let (_, explicitly_allowed) = clients
        .validate_object_url_with_scope("https://acct.r2.cloudflarestorage.com/bucket/obj")
        .unwrap();
    assert!(!explicitly_allowed);

    clients.apply_welcome(&WelcomeInfo {
        labd_instance_id: "inst".into(),
        effective_max_vms: None,
        memory_reserve_mib: 0,
        artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
        artifact_storage_origin: Some("https://169.254.169.254".into()),
    });
    assert!(
        clients
            .validate_object_url("https://169.254.169.254/latest/meta-data/")
            .is_err()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let err = clients
        .object_client
        .get(format!("http://localhost:{port}/probe"))
        .send()
        .await
        .unwrap_err();
    assert!(
        err.is_connect() || err.to_string().contains("blocked"),
        "{err}"
    );
}

#[tokio::test]
async fn headerless_206_partial_content_is_rejected_and_cleans_part() {
    let payload = b"0123456789abcdef".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));

    let srv = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async { (AxumStatus::PARTIAL_CONTENT, b"89abcdef".to_vec()) }),
    ))
    .await;
    let clients = fast_clients(&srv.base, "labnode_tok", None);

    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();
    let dest = cache.artifact_path(&sha, "qcow2").unwrap();
    let part = part_path_for(&dest);
    std::fs::write(&part, b"01234567").unwrap();

    let err = cache
        .download_artifact_to_path(
            &clients,
            &format!("/api/node/artifacts/{sha}"),
            &sha,
            payload.len() as u64,
            &dest,
            false,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Content-Range"), "{err}");
    assert!(!part.exists());
}

#[tokio::test]
async fn oversized_download_is_capped_before_writing_excess_bytes() {
    let expected = b"small".to_vec();
    let sha = hex::encode(Sha256::digest(&expected));
    let huge = vec![b'x'; 64 * 1024];

    let srv = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get(move || {
            let body_bytes = huge.clone();
            async move {
                let stream = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
                    bytes::Bytes::from(body_bytes),
                )]);
                (AxumStatus::OK, axum::body::Body::from_stream(stream))
            }
        }),
    ))
    .await;
    let clients = fast_clients(&srv.base, "labnode_tok", None);

    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let dest = cache.artifact_path(&sha, "qcow2").unwrap();

    let err = cache
        .download_artifact_to_path(
            &clients,
            &format!("/api/node/artifacts/{sha}"),
            &sha,
            expected.len() as u64,
            &dest,
            false,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("exceeded maximum allowed size"),
        "{err}"
    );
    assert!(!part_path_for(&dest).exists() && !dest.exists());
}

#[tokio::test]
async fn download_retries_on_429_with_retry_after() {
    let payload = b"retry-after-download-payload".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));
    let hits = Arc::new(AtomicUsize::new(0));

    let srv = spawn_router(Router::new().route(
        "/api/node/artifacts/{sha}",
        get({
            let (h, body) = (hits.clone(), payload.clone());
            move || {
                let (h, body) = (h.clone(), body.clone());
                async move {
                    if h.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (
                            AxumStatus::TOO_MANY_REQUESTS,
                            [(header::RETRY_AFTER, "0")],
                            "rate limited",
                        )
                            .into_response();
                    }
                    (AxumStatus::OK, body).into_response()
                }
            }
        }),
    ))
    .await;

    let mut cfg = ArtifactClientConfig::new(&srv.base, "labnode_tok");
    cfg.max_retries = 2;
    cfg.retry_min_delay = Duration::from_millis(1);
    cfg.retry_max_delay = Duration::from_millis(2);
    let clients = ArtifactHttpClients::new(cfg).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let dest = cache.artifact_path(&sha, "qcow2").unwrap();
    let out = cache
        .download_artifact_to_path(
            &clients,
            &format!("/api/node/artifacts/{sha}"),
            &sha,
            payload.len() as u64,
            &dest,
            false,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out, dest);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[tokio::test]
async fn evict_entries_supports_all_unused_and_targeted_and_skips_in_use_or_locked() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();

    let (sha1, sha2, sha_ref, sha_busy, sha_missing) = (
        "1".repeat(64),
        "2".repeat(64),
        "3".repeat(64),
        "4".repeat(64),
        "5".repeat(64),
    );
    let p1 = cache.artifact_path(&sha1, "qcow2").unwrap();
    let p2 = cache.artifact_path(&sha2, "iso").unwrap();
    let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
    let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
    std::fs::write(&p1, [1u8; 1024]).unwrap();
    std::fs::write(&p2, [2u8; 2048]).unwrap();
    std::fs::write(&p_ref, [3u8; 4096]).unwrap();
    std::fs::write(&p_busy, [4u8; 4096]).unwrap();

    assert!(
        cache
            .evict_entries(&["not-a-sha".into()], false, no_refs)
            .await
            .is_err()
    );

    let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();
    let targeted = cache
        .evict_entries(
            &[sha1.to_uppercase(), sha_ref.clone(), sha_missing],
            false,
            refs_with(p_ref.clone()),
        )
        .await
        .unwrap();
    assert_eq!(targeted.evicted, vec![sha1]);
    assert_eq!(targeted.skipped_in_use, vec![sha_ref.clone()]);
    assert_eq!(targeted.freed_bytes, 1024);
    assert!(!p1.exists() && p2.exists() && p_ref.exists() && p_busy.exists());

    let all_unused = cache
        .evict_entries(&[], true, refs_with(p_ref.clone()))
        .await
        .unwrap();
    assert_eq!(all_unused.evicted, vec![sha2]);
    assert_eq!(all_unused.skipped_in_use, vec![sha_ref, sha_busy]);
    assert_eq!(all_unused.freed_bytes, 2048);
    assert!(!p2.exists() && p_ref.exists() && p_busy.exists());
}
