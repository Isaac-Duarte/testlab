use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write as _};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use lab_node_proto::WelcomeInfo;
use lab_node_proto::fsutil::part_path_for;
use lab_node_proto::protocol::DEFAULT_ARTIFACT_CHUNK_BYTES;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode as AxumStatus, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::net::TcpListener;

use super::*;

async fn spawn_router(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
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
        "control_client must send Bearer token"
    );
    assert_eq!(sha, st.expected_sha);
    let hit = st.control_hits.fetch_add(1, Ordering::SeqCst);
    let loc = format!("{}/bucket/goldens/{sha}?sig=v{hit}", st.r2_base);
    (AxumStatus::FOUND, [(header::LOCATION, loc)]).into_response()
}

async fn r2_object_handler(State(st): State<MockR2State>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::AUTHORIZATION) || headers.contains_key("CF-Access-Client-Id") {
        st.saw_auth_on_object.fetch_add(1, Ordering::SeqCst);
    }
    let hit = st.object_hits.fetch_add(1, Ordering::SeqCst);

    // Parse optional Range: bytes=<start>-
    let start: usize = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.strip_suffix('-'))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);

    // Simulate presigned URL expiry (403) on second attempt to verify re-sign + Range resume!
    if st.fail_first_with_403.load(Ordering::SeqCst) > 0 && hit == 1 {
        st.fail_first_with_403.store(0, Ordering::SeqCst);
        return AxumStatus::FORBIDDEN.into_response();
    }

    let total = st.payload.len();
    let mut slice = st.payload[start..].to_vec();

    // Simulate mid-transfer truncation on first attempt!
    let trunc = st.truncate_first_bytes.swap(0, Ordering::SeqCst);
    if trunc > 0 && start == 0 {
        slice.truncate(trunc);
    }

    if start > 0 {
        let end = start + slice.len() - 1;
        let cr = format!("bytes {start}-{end}/{total}");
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

    // Separate mock object-storage server (different port = different origin).
    let r2_hits = Arc::new(AtomicUsize::new(0));
    let saw_auth = Arc::new(AtomicUsize::new(0));
    let fail_403 = Arc::new(AtomicUsize::new(1));
    let trunc_first = Arc::new(AtomicUsize::new(20 * 1024));

    // Bind object server first so we know its origin URL.
    let r2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let r2_addr = r2_listener.local_addr().unwrap();
    let r2_origin = format!("http://{r2_addr}");

    let st = MockR2State {
        payload: Arc::new(payload.clone()),
        expected_sha: sha.clone(),
        r2_base: r2_origin.clone(),
        control_hits: Arc::new(AtomicUsize::new(0)),
        object_hits: r2_hits.clone(),
        saw_auth_on_object: saw_auth.clone(),
        fail_first_with_403: fail_403,
        truncate_first_bytes: trunc_first,
    };

    let r2_app = Router::new()
        .route("/bucket/goldens/{sha}", get(r2_object_handler))
        .with_state(st.clone());
    tokio::spawn(async move {
        axum::serve(r2_listener, r2_app).await.unwrap();
    });

    let ctrl_app = Router::new()
        .route("/api/node/artifacts/{sha}", get(ctrl_redirect_handler))
        .with_state(st.clone());
    let ctrl_base = spawn_router(ctrl_app).await;

    let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_test_secret");
    client_cfg.cf_service_token = Some(("cid".into(), Zeroizing::new("csec".into())));
    client_cfg.welcome_storage_origin = Some(r2_origin.clone());
    client_cfg.allow_storage_origin = Some(r2_origin);
    client_cfg.retry_min_delay = Duration::from_millis(5);
    client_cfg.retry_max_delay = Duration::from_millis(20);
    let clients = Arc::new(ArtifactHttpClients::new(client_cfg).unwrap());

    let tmp = tempfile::tempdir().unwrap();
    let cache = Arc::new(NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path())));
    let cancel = CancellationToken::new();

    // Fire 4 concurrent pulls for the SAME sha256 -> single-flight deduplication!
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let c = cache.clone();
        let cl = clients.clone();
        let s = sha.clone();
        let tok = cancel.clone();
        let len = payload.len() as u64;
        tasks.push(tokio::spawn(async move {
            c.ensure_artifact(&cl, &s, "qcow2", len, &TransferObserver::noop(), &tok)
                .await
        }));
    }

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
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o444);
        }
    }

    // Zero bearer or CF auth headers ever reached object storage!
    assert_eq!(saw_auth.load(Ordering::SeqCst), 0);
    // Attempt 1: truncated at 20 KiB; Attempt 2: 403 expired; Attempt 3: 206 resume completes.
    // Only ONE caller ran this sequence (3 hits total, NOT 4 * 3 = 12)!
    assert_eq!(st.control_hits.load(Ordering::SeqCst), 3);
    assert_eq!(r2_hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn r2_origin_pin_rejects_mismatched_redirect() {
    let payload = b"secret-bytes".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));

    let ctrl_app = Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async {
            (
                AxumStatus::FOUND,
                [(header::LOCATION, "https://evil.example.com/bucket/obj")],
            )
        }),
    );
    let ctrl_base = spawn_router(ctrl_app).await;

    let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_test_secret");
    client_cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
    let clients = ArtifactHttpClients::new(client_cfg).unwrap();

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

    let p_clone = Arc::new(payload.clone());
    let h_clone = hits.clone();
    let ctrl_app = Router::new().route(
        "/api/node/artifacts/{sha}",
        get(move |headers: HeaderMap| {
            let p = p_clone.clone();
            let h = h_clone.clone();
            async move {
                let n = h.fetch_add(1, Ordering::SeqCst);
                let start: usize = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.strip_suffix('-'))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                if n == 0 {
                    // First request truncates halfway through.
                    (AxumStatus::OK, p[..16_000].to_vec()).into_response()
                } else {
                    assert_eq!(start, 16_000);
                    let end = p.len() - 1;
                    let cr = format!("bytes {start}-{end}/{}", p.len());
                    (
                        AxumStatus::PARTIAL_CONTENT,
                        [(header::CONTENT_RANGE, cr)],
                        p[start..].to_vec(),
                    )
                        .into_response()
                }
            }
        }),
    );
    let ctrl_base = spawn_router(ctrl_app).await;

    let mut client_cfg = ArtifactClientConfig::new(&ctrl_base, "labnode_localfs_token");
    client_cfg.retry_min_delay = Duration::from_millis(5);
    client_cfg.retry_max_delay = Duration::from_millis(10);
    let clients = ArtifactHttpClients::new(client_cfg).unwrap();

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
async fn local_artifact_dir_sparse_copy_and_symlink_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    let local_dir = tmp.path().join("local-goldens");
    std::fs::create_dir_all(&local_dir).unwrap();

    // Create a sparse file: 4 KiB data, 1 MiB hole, 4 KiB data.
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
    // Keep src writable (0644) so hardlink is bypassed and we exercise copy_sparse or reflink.
    let mut cfg = ArtifactCacheConfig::new(tmp.path().join("node-data"));
    cfg.local_artifact_dir = Some(local_dir.clone());
    let cache = NodeArtifactCache::new(cfg);

    // Dummy clients (never contacted on local_artifact_dir fast path).
    let clients =
        ArtifactHttpClients::new(ArtifactClientConfig::new("http://127.0.0.1:9", "tok")).unwrap();

    let cached = cache
        .ensure_artifact(
            &clients,
            &sha,
            "qcow2",
            sparse_data.len() as u64,
            &TransferObserver::noop(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        !std::fs::symlink_metadata(&cached)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&cached).unwrap(), sparse_data);

    // Symlink inside local_artifact_dir must be strictly refused.
    #[cfg(unix)]
    {
        let target = tmp.path().join("outside.qcow2");
        std::fs::write(&target, b"symlink-target").unwrap();
        let sym_sha = hex::encode(Sha256::digest(b"symlink-target"));
        let sym_path = local_dir.join(format!("{sym_sha}.qcow2"));
        std::os::unix::fs::symlink(&target, &sym_path).unwrap();

        let err = cache
            .ensure_artifact(
                &clients,
                &sym_sha,
                "qcow2",
                14,
                &TransferObserver::noop(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("symlink"), "{err}");
    }
}

#[tokio::test]
async fn safe_lru_eviction_skips_referenced_backing_files_and_busy_locks() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();

    let sha_ref = "1".repeat(64);
    let sha_busy = "2".repeat(64);
    let sha_old = "3".repeat(64);
    let sha_new = "4".repeat(64);

    let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
    let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
    let p_old = cache.artifact_path(&sha_old, "qcow2").unwrap();
    let p_new = cache.artifact_path(&sha_new, "qcow2").unwrap();

    let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (idx, p) in [&p_ref, &p_busy, &p_old, &p_new].iter().enumerate() {
        let mut f = File::create(p).unwrap();
        f.write_all(&vec![idx as u8; 1024]).unwrap();
        f.set_modified(base_time + Duration::from_secs(idx as u64 * 100))
            .unwrap();
    }

    // Hold single-flight lock on sha_busy.
    let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();

    let ref_path = p_ref.clone();
    let report = cache
        .evict_lru(3072, move || {
            let mut paths = HashSet::new();
            paths.insert(ref_path.clone());
            Ok((paths, HashSet::new()))
        })
        .await
        .unwrap();

    // p_ref is oldest but referenced -> skipped; p_busy is second oldest but locked -> skipped;
    // p_old is evicted bringing total from 4096 -> 3072 (<= 3072); p_new kept!
    assert_eq!(report.skipped_referenced, 1);
    assert_eq!(report.skipped_busy, 1);
    assert_eq!(report.evicted_files, vec![p_old.clone()]);
    assert_eq!(report.freed_bytes, 1024);
    assert_eq!(report.remaining_bytes, 3072);
    assert!(p_ref.exists());
    assert!(p_busy.exists());
    assert!(!p_old.exists());
    assert!(p_new.exists());
}

#[tokio::test]
async fn targeted_evict_sha256_evicts_unreferenced_skips_in_use_or_busy_and_handles_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    std::fs::create_dir_all(cache.cache_dir()).unwrap();

    let sha_evict = "a".repeat(64);
    let sha_ref = "b".repeat(64);
    let sha_busy = "c".repeat(64);
    let sha_missing = "d".repeat(64);

    let p_evict = cache.artifact_path(&sha_evict, "qcow2").unwrap();
    let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
    let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
    for p in [&p_evict, &p_ref, &p_busy] {
        std::fs::write(p, [7u8; 2048]).unwrap();
    }

    // 1. Unreferenced cached image -> evicted cleanly and absent_after() == true.
    let res = cache
        .evict_sha256(&sha_evict.to_uppercase(), || {
            Ok((HashSet::new(), HashSet::new()))
        })
        .await
        .unwrap();
    assert!(res.absent_after());
    assert_eq!(res.evicted_files, vec![p_evict.clone()]);
    assert_eq!(res.freed_bytes, 2048);
    assert!(!p_evict.exists());

    // 2. Referenced backing file -> refused/skipped, file preserved, absent_after() == false.
    let ref_path = p_ref.clone();
    let res_ref = cache
        .evict_sha256(&sha_ref, move || {
            let mut paths = HashSet::new();
            paths.insert(ref_path.clone());
            Ok((paths, HashSet::new()))
        })
        .await
        .unwrap();
    assert!(!res_ref.absent_after());
    assert!(res_ref.skipped_referenced);
    assert!(res_ref.evicted_files.is_empty());
    assert!(p_ref.exists());

    // 3. Busy single-flight lock -> skipped without blocking, file preserved.
    let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();
    let res_busy = cache
        .evict_sha256(&sha_busy, || Ok((HashSet::new(), HashSet::new())))
        .await
        .unwrap();
    assert!(!res_busy.absent_after());
    assert!(res_busy.skipped_busy);
    assert!(p_busy.exists());

    // 4. Absent sha256 -> clean no-op with absent_after() == true.
    let res_missing = cache
        .evict_sha256(&sha_missing, || Ok((HashSet::new(), HashSet::new())))
        .await
        .unwrap();
    assert!(res_missing.absent_after());
    assert!(res_missing.evicted_files.is_empty());
    assert_eq!(res_missing.freed_bytes, 0);

    // 5. Invalid sha256 (path traversal) -> rejected.
    assert!(
        cache
            .evict_sha256("../escape", || Ok((HashSet::new(), HashSet::new())))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn pack_artifact_cache_pull_and_lru_eviction() {
    let p1 = b"pack-installer-v1".to_vec();
    let sha1 = hex::encode(Sha256::digest(&p1));
    let p2 = b"pack-installer-v2".to_vec();
    let sha2 = hex::encode(Sha256::digest(&p2));

    let map = Arc::new(HashMap::from([
        (sha1.clone(), p1.clone()),
        (sha2.clone(), p2.clone()),
    ]));
    let app = Router::new().route(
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
    );
    let base = spawn_router(app).await;
    let clients =
        ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_pack_tok")).unwrap();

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

    // Make f1 older than f2 so LRU evicts f1 first.
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::open(&f1).unwrap().set_modified(t0).unwrap();
    File::open(&f2)
        .unwrap()
        .set_modified(t0 + Duration::from_secs(60))
        .unwrap();

    let rep = cache.evict_pack_cache_lru(p2.len() as u64).await.unwrap();
    assert_eq!(rep.evicted_files, vec![f1.clone()]);
    assert!(!f1.exists());
    assert!(f2.exists());
}

#[tokio::test]
async fn sha256_mismatch_discards_part_and_fails() {
    let app = Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async { (AxumStatus::OK, b"corrupted-payload".to_vec()) }),
    );
    let base = spawn_router(app).await;
    let clients =
        ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_tok")).unwrap();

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
    assert!(!cache.artifact_path(&want_sha, "qcow2").unwrap().exists());
    assert!(
        !part_path_for(&cache.artifact_path(&want_sha, "qcow2").unwrap()).exists(),
        "corrupted .part must be removed"
    );
}

#[test]
fn dual_client_ssrf_rejects_private_origin_without_opt_in_and_insecure_control() {
    // Non-loopback http:// controller rejected without --insecure-http.
    assert!(
        ArtifactHttpClients::new(ArtifactClientConfig::new("http://192.168.1.10:7610", "tok"))
            .is_err()
    );

    // Even if controller advertises metadata/private storage origin, object_client refuses
    // unless --allow-storage-origin explicitly opted in!
    let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
    cfg.welcome_storage_origin = Some("https://169.254.169.254".into());
    let clients = ArtifactHttpClients::new(cfg).unwrap();
    assert!(
        clients
            .validate_object_url("https://169.254.169.254/latest/meta-data/")
            .is_err()
    );

    // Non-HTTPS storage origin also refused without opt-in.
    let mut cfg2 = ArtifactClientConfig::new("https://lab.example.com", "tok");
    cfg2.welcome_storage_origin = Some("http://acct.r2.cloudflarestorage.com".into());
    let clients2 = ArtifactHttpClients::new(cfg2).unwrap();
    assert!(
        clients2
            .validate_object_url("http://acct.r2.cloudflarestorage.com/bucket/key")
            .is_err()
    );
}

#[tokio::test]
async fn safe_dns_resolver_remains_active_for_non_matching_origins_when_allow_origin_set() {
    // Operator opts into a specific LAN MinIO origin, while controller advertises a different
    // HTTPS hostname (which could attempt DNS rebinding to loopback/RFC1918/metadata).
    let mut cfg = ArtifactClientConfig::new("https://lab.example.com", "tok");
    cfg.allow_storage_origin = Some("http://10.0.0.5:9000".into());
    cfg.welcome_storage_origin = Some("https://acct.r2.cloudflarestorage.com".into());
    let clients = ArtifactHttpClients::new(cfg).unwrap();

    // Non-matching public HTTPS URL is NOT flagged as explicitly_allowed, so object_request
    // routes through `object_client` (which ALWAYS carries SafeDnsResolver).
    let (_, explicitly_allowed) = clients
        .validate_object_url_with_scope("https://acct.r2.cloudflarestorage.com/bucket/obj")
        .unwrap();
    assert!(!explicitly_allowed);

    // Even with allow_storage_origin set, a different private origin advertised by Welcome
    // is still rejected outright!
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

    // Verify `object_client` itself enforces SafeDnsResolver (blocks 127.0.0.1 at DNS layer
    // even if a request were sent directly to a local listener).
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

    // Server returns 206 Partial Content WITHOUT a Content-Range header.
    let app = Router::new().route(
        "/api/node/artifacts/{sha}",
        get(|| async { (AxumStatus::PARTIAL_CONTENT, b"89abcdef".to_vec()) }),
    );
    let base = spawn_router(app).await;
    let clients =
        ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_tok")).unwrap();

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
    assert!(
        err.to_string().contains("Content-Range"),
        "expected missing Content-Range rejection, got: {err}"
    );
    assert!(!part.exists(), "partial file should be cleaned up");
}

#[tokio::test]
async fn oversized_download_is_capped_before_writing_excess_bytes() {
    let expected = b"small".to_vec();
    let sha = hex::encode(Sha256::digest(&expected));
    let huge = vec![b'x'; 64 * 1024];

    // Stream without Content-Length (chunked) exceeding expected_size.
    let app = Router::new().route(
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
    );
    let base = spawn_router(app).await;
    let clients =
        ArtifactHttpClients::new(ArtifactClientConfig::new(&base, "labnode_tok")).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let cache = NodeArtifactCache::new(ArtifactCacheConfig::new(tmp.path()));
    let dest = cache.artifact_path(&sha, "qcow2").unwrap();
    let part = part_path_for(&dest);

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
        "expected size cap error, got: {err}"
    );
    assert!(!part.exists(), "oversized .part must be removed");
    assert!(!dest.exists());
}

#[tokio::test]
async fn download_retries_on_429_with_retry_after() {
    struct GuardedServer {
        base: String,
        handle: tokio::task::JoinHandle<()>,
    }
    impl Drop for GuardedServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    let payload = b"retry-after-download-payload".to_vec();
    let sha = hex::encode(Sha256::digest(&payload));
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let body = payload.clone();

    let app = Router::new().route(
        "/api/node/artifacts/{sha}",
        get(move || {
            let h = h.clone();
            let body = body.clone();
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
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let server = GuardedServer { base, handle };

    let mut cfg = ArtifactClientConfig::new(&server.base, "labnode_tok");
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

    let sha_unused_1 = "1".repeat(64);
    let sha_unused_2 = "2".repeat(64);
    let sha_ref = "3".repeat(64);
    let sha_busy = "4".repeat(64);
    let sha_missing = "5".repeat(64);

    let p1 = cache.artifact_path(&sha_unused_1, "qcow2").unwrap();
    let p2 = cache.artifact_path(&sha_unused_2, "iso").unwrap();
    let p_ref = cache.artifact_path(&sha_ref, "qcow2").unwrap();
    let p_busy = cache.artifact_path(&sha_busy, "qcow2").unwrap();
    std::fs::write(&p1, [1u8; 1024]).unwrap();
    std::fs::write(&p2, [2u8; 2048]).unwrap();
    std::fs::write(&p_ref, [3u8; 4096]).unwrap();
    std::fs::write(&p_busy, [4u8; 4096]).unwrap();

    // Invalid digest is rejected upfront before mutating anything.
    assert!(
        cache
            .evict_entries(&["not-a-sha".into()], false, || Ok((
                HashSet::new(),
                HashSet::new()
            )))
            .await
            .is_err()
    );

    // Hold lock on sha_busy and mark p_ref as an active backing file.
    let _busy_guard = cache.lock_sha256(&sha_busy).await.unwrap();
    let ref_path = p_ref.clone();

    // Targeted eviction of sha_unused_1 + sha_ref + sha_missing:
    let targeted = cache
        .evict_entries(
            &[
                sha_unused_1.to_uppercase(),
                sha_ref.clone(),
                sha_missing.clone(),
            ],
            false,
            move || {
                let mut paths = HashSet::new();
                paths.insert(ref_path.clone());
                Ok((paths, HashSet::new()))
            },
        )
        .await
        .unwrap();
    assert_eq!(targeted.evicted, vec![sha_unused_1.clone()]);
    assert_eq!(targeted.skipped_in_use, vec![sha_ref.clone()]);
    assert_eq!(targeted.freed_bytes, 1024);
    assert!(!p1.exists());
    assert!(p2.exists());
    assert!(p_ref.exists());
    assert!(p_busy.exists());

    // `all_unused = true` evicts remaining unused sha_unused_2 while skipping sha_ref & sha_busy.
    let ref_path = p_ref.clone();
    let all_unused = cache
        .evict_entries(&[], true, move || {
            let mut paths = HashSet::new();
            paths.insert(ref_path.clone());
            Ok((paths, HashSet::new()))
        })
        .await
        .unwrap();
    assert_eq!(all_unused.evicted, vec![sha_unused_2]);
    assert_eq!(all_unused.skipped_in_use, vec![sha_ref, sha_busy]);
    assert_eq!(all_unused.freed_bytes, 2048);
    assert!(!p2.exists());
    assert!(p_ref.exists());
    assert!(p_busy.exists());
}
