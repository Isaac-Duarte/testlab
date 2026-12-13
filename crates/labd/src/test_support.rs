//! Helpers for testing labd (and things that talk to it) without libvirt or Cloudflare Access.
//! Enabled in this crate's tests and, for other crates, via the `test-support` feature.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use lab_core::{
    HostCapacity, Job, JobState, LabResult, Machine, MachineState, NodeCapacity, OsFamily,
    ProviderKind, Resources,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::auth::{
    AuthMethod, CloudflareAccessAuth, CompositeAuth, Identity, IdentityResolver, ResolvedAuth,
    RsaPublicKeyJwk,
};
use crate::capacity::FixedProbe;
use crate::config::{AuthConfig, CloudflareAccessConfig, Config};
use crate::images::{FakeImages, ImageCatalog};
use crate::providers::{NodeHandle, NodeRegistry};
use crate::state::{AppState, Deps};
use crate::storage::fs::{Fs, MountEntry, RealFs};

pub use crate::fake::{FakeBarrier, FakeProvider, MUTATING_METHODS};

/// Generate an ephemeral 2048-bit RSA keypair and its JWK `(n, e)` components for JWT tests.
pub fn test_rsa_keypair() -> (aws_lc_rs::signature::RsaKeyPair, RsaPublicKeyJwk) {
    use aws_lc_rs::encoding::AsDer as _;
    use aws_lc_rs::rsa::{KeySize, PrivateDecryptingKey};
    use aws_lc_rs::signature::{KeyPair as _, RsaKeyPair};

    let priv_key = PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("generate RSA2048");
    let pkcs8 = priv_key.as_der().expect("pkcs8 der");
    let kp = RsaKeyPair::from_pkcs8(pkcs8.as_ref()).expect("RsaKeyPair");
    let der = kp.public_key().as_ref();
    let (n, e) = parse_pkcs1_rsa_public_key_der(der);
    (kp, RsaPublicKeyJwk { n, e })
}

/// Sign a JSON header + payload as a compact RS256 JWS (`header.payload.signature`).
pub fn sign_rs256_jwt(
    kp: &aws_lc_rs::signature::RsaKeyPair,
    header: &serde_json::Value,
    payload: &serde_json::Value,
) -> String {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::RSA_PKCS1_SHA256;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).expect("encode header"));
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).expect("encode payload"));
    let signing_input = format!("{h}.{p}");
    let rng = SystemRandom::new();
    let mut sig = vec![0u8; kp.public_modulus_len()];
    kp.sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
        .expect("RS256 sign");
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(&sig))
}

/// Minimal DER parser for PKCS#1 `RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }`.
fn parse_pkcs1_rsa_public_key_der(der: &[u8]) -> (Vec<u8>, Vec<u8>) {
    fn read_tlv(input: &[u8], expected_tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], expected_tag, "unexpected DER tag");
        let (len, rest) = if input[1] & 0x80 == 0 {
            (usize::from(input[1]), &input[2..])
        } else {
            let nbytes = usize::from(input[1] & 0x7f);
            let mut len = 0usize;
            for &b in &input[2..2 + nbytes] {
                len = (len << 8) | usize::from(b);
            }
            (len, &input[2 + nbytes..])
        };
        (&rest[..len], &rest[len..])
    }
    fn strip_leading_zero(b: &[u8]) -> Vec<u8> {
        b.strip_prefix(&[0]).unwrap_or(b).to_vec()
    }
    let (seq, _) = read_tlv(der, 0x30);
    let (n, rest) = read_tlv(seq, 0x02);
    let (e, _) = read_tlv(rest, 0x02);
    (strip_leading_zero(n), strip_leading_zero(e))
}

/// Header naming the test identity for a request (only honoured by [`HeaderIdentity`]).
pub const TEST_USER_HEADER: &str = "x-test-user";

/// Identity = the `x-test-user` header; no header → unauthenticated.
pub struct HeaderIdentity;

#[async_trait]
impl IdentityResolver for HeaderIdentity {
    async fn identify(
        &self,
        _: Option<SocketAddr>,
        h: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>> {
        Ok(h.get(TEST_USER_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|login| ResolvedAuth {
                identity: Identity {
                    login: login.to_lowercase(),
                    display_name: login.split('@').next().unwrap_or(login).to_owned(),
                },
                method: AuthMethod::Dev,
            }))
    }
}

/// A roomy host: 128 GiB RAM with 96 GiB available, 16 GiB reserved.
pub fn roomy_host() -> HostCapacity {
    HostCapacity {
        hostname: "labhost".into(),
        memory_total_mib: 131_072,
        memory_available_mib: 98_304,
        memory_reserved_mib: 16_384,
        disk_total_gib: 2000,
        disk_free_gib: 1500,
        cpu_threads: 32,
        storage: vec![],
        nodes: vec![],
        storage_backend: lab_core::StorageBackendKind::LocalFs,
    }
}

pub struct TestApp {
    pub state: AppState,
    pub provider: Arc<FakeProvider>,
    pub probe: Arc<FixedProbe>,
    pub router: axum::Router,
    _dir: tempfile::TempDir,
    _test_db: Option<crate::db::TestDb>,
}

impl TestApp {
    /// Assemble a [`TestApp`] from custom state, providers, probe, router, and temp dir.
    pub fn from_parts(
        state: AppState,
        provider: Arc<FakeProvider>,
        probe: Arc<FixedProbe>,
        router: axum::Router,
        dir: tempfile::TempDir,
    ) -> Self {
        Self {
            state,
            provider,
            probe,
            router,
            _dir: dir,
            _test_db: None,
        }
    }

    /// Assemble a [`TestApp`] carrying an isolated [`crate::db::TestDb`] drop guard.
    pub fn from_parts_with_db(
        state: AppState,
        provider: Arc<FakeProvider>,
        probe: Arc<FixedProbe>,
        router: axum::Router,
        dir: tempfile::TempDir,
        test_db: crate::db::TestDb,
    ) -> Self {
        Self {
            state,
            provider,
            probe,
            router,
            _dir: dir,
            _test_db: Some(test_db),
        }
    }
}

/// A full labd (isolated PostgreSQL DB, `FakeProvider` on `"local"` node, header identities, fixed host).
pub async fn test_app() -> TestApp {
    test_app_with(Arc::new(FakeImages)).await
}

pub async fn test_app_with(images: Arc<dyn ImageCatalog>) -> TestApp {
    test_app_custom(images, |_| {}).await
}

/// Like [`test_app_with`], with a hook to adjust the config first.
pub async fn test_app_custom(
    images: Arc<dyn ImageCatalog>,
    tweak: impl FnOnce(&mut Config),
) -> TestApp {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = crate::db::TestDb::create().await.expect("create test db");
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    tweak(&mut config);
    let db = test_db.pool.clone();
    crate::db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .expect("seed local node");
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        crate::db::LOCAL_NODE_ID,
        "Local host",
        provider.clone(),
        config.memory_reserve_mib,
    )));
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images,
        secrets: std::sync::Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .expect("app state");
    crate::lifecycle::init(&state)
        .await
        .expect("lifecycle settings");
    TestApp {
        router: crate::app(state.clone()),
        state,
        provider,
        probe,
        _dir: dir,
        _test_db: Some(test_db),
    }
}

/// A [`TestApp`] wired with production [`CompositeAuth`] (Bearer API tokens, optional static-key
/// Cloudflare Access JWT verifier, and optional local/OIDC session authentication).
pub struct CompositeTestApp {
    pub app: TestApp,
    pub rsa_keypair: aws_lc_rs::signature::RsaKeyPair,
    pub cf_cfg: Option<CloudflareAccessConfig>,
}

/// Build a [`CompositeTestApp`] with `images` and a `Config` tweak closure.
///
/// Defaults to Cloudflare Access configured for `your-team.cloudflareaccess.com` (`aud-1`,
/// `alice@example.com`). Set `config.auth.cloudflare_access = None` inside `tweak` for pure
/// Bearer / local-auth / OIDC tests.
pub async fn composite_test_app(
    images: Arc<dyn ImageCatalog>,
    tweak: impl FnOnce(&mut Config),
) -> CompositeTestApp {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = crate::db::TestDb::create().await.expect("create test db");
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        auth: AuthConfig {
            cloudflare_access: Some(CloudflareAccessConfig {
                team_domain: "your-team.cloudflareaccess.com".into(),
                aud: vec!["aud-1".into()],
                allowed_emails: vec!["alice@example.com".into()],
            }),
            ..AuthConfig::default()
        },
        ..Config::default()
    };
    tweak(&mut config);
    let db = test_db.pool.clone();
    crate::db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .expect("seed local node");
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        crate::db::LOCAL_NODE_ID,
        "Local host",
        provider.clone(),
        config.memory_reserve_mib,
    )));
    let (rsa_keypair, jwk) = test_rsa_keypair();
    let cf_cfg = config.auth.cloudflare_access.clone();
    let cf = cf_cfg.clone().map(|cfg| {
        let mut keys = HashMap::new();
        keys.insert("k1".to_owned(), jwk.clone());
        keys.insert("kid-1".to_owned(), jwk);
        CloudflareAccessAuth::with_static_keys(cfg, keys)
    });
    let local_enabled = config.auth.local.enabled || config.auth.oidc.is_some();
    let allow_insecure_cookie = config.auth.local.allow_insecure_lan_cookie;
    let auth = Arc::new(CompositeAuth::with_options(
        db.clone(),
        cf,
        local_enabled,
        allow_insecure_cookie,
    ));
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth,
        probe: probe.clone(),
        images,
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .expect("app state");
    crate::lifecycle::init(&state)
        .await
        .expect("lifecycle settings");
    let router = crate::app(state.clone());
    CompositeTestApp {
        app: TestApp::from_parts_with_db(state, provider, probe, router, dir, test_db),
        rsa_keypair,
        cf_cfg,
    }
}

/// Sign an RS256 Cloudflare Access application JWT (`kid = "k1"`) for `email`.
pub fn sign_cf_jwt(
    kp: &aws_lc_rs::signature::RsaKeyPair,
    team_domain: &str,
    aud: &str,
    email: &str,
) -> String {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sign_rs256_jwt(
        kp,
        &json!({ "alg": "RS256", "kid": "k1" }),
        &json!({
            "iss": format!("https://{team_domain}"),
            "aud": [aud],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": format!("sub-{email}"),
            "email": email,
        }),
    )
}

/// Send an arbitrary [`Request`] through `router` and decode JSON (or fallback UTF-8 string).
pub async fn send_raw(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = router.clone().oneshot(req).await.expect("router oneshot");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read response body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, body)
}

/// Issue a JSON HTTP request against `router` using optional [`TEST_USER_HEADER`].
pub async fn call_json(
    router: &Router,
    method: &str,
    uri: &str,
    user: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(u) = user {
        req = req.header(TEST_USER_HEADER, u);
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .expect("build json request");
    let (status, _, val) = send_raw(router, req).await;
    (status, val)
}

/// Issue a JSON HTTP request authenticated with `Authorization: Bearer <token>`.
pub async fn bearer_call(
    router: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .expect("build bearer request");
    let (status, _, val) = send_raw(router, req).await;
    (status, val)
}

/// Issue a `GET` request authenticated as `user` via [`TEST_USER_HEADER`].
pub async fn get_json(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Value) {
    call_json(&app.router, "GET", uri, Some(user), None).await
}

/// Issue a `POST` request with a JSON body authenticated as `user` via [`TEST_USER_HEADER`].
pub async fn post_json(app: &TestApp, uri: &str, user: &str, body: Value) -> (StatusCode, Value) {
    call_json(&app.router, "POST", uri, Some(user), Some(body)).await
}

/// Poll PostgreSQL until job `id` reaches a terminal [`JobState`], panicking if `timeout` elapses.
pub async fn wait_job_db(db: &crate::db::Db, id: Uuid, timeout: Duration) -> Job {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let j = crate::db::get_job(db, id)
            .await
            .expect("query job")
            .unwrap_or_else(|| panic!("job {id} not found in database"));
        if matches!(
            j.state,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled
        ) {
            return j;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {id} ({:?}) did not finish within {timeout:?}; last state={:?} progress={:?}",
            j.kind,
            j.state,
            j.progress
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Poll PostgreSQL until job `id` finishes and assert [`JobState::Succeeded`].
pub async fn wait_job_ok(db: &crate::db::Db, id: Uuid) -> Job {
    let job = wait_job_db(db, id, Duration::from_secs(10)).await;
    assert_eq!(job.state, JobState::Succeeded, "job {id} failed: {job:?}");
    job
}

/// Create a Linux test machine and wait for its create job to succeed, returning the machine JSON.
pub async fn create_ready_machine(app: &TestApp, user: &str, name: &str) -> Value {
    let (s, v) = post_json(
        app,
        "/api/machines",
        user,
        json!({
            "name": name,
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "create {name}: {v}");
    let jid: Uuid = v["job"]["id"]
        .as_str()
        .expect("job id")
        .parse()
        .expect("job uuid");
    wait_job_ok(&app.state.db, jid).await;
    let mid = v["machine"]["id"].as_str().expect("machine id");
    let (_, m) = get_json(app, &format!("/api/machines/{mid}"), user).await;
    m
}

/// Construct a baseline [`Machine`] record for database / service unit tests.
pub fn sample_machine(owner_id: Uuid, owner_login: &str, node_id: &str, name: &str) -> Machine {
    let now = crate::db::now();
    Machine {
        id: Uuid::new_v4(),
        name: name.to_owned(),
        owner_id,
        owner_login: owner_login.to_owned(),
        os: OsFamily::Linux,
        os_variant: "debian-12".to_owned(),
        provider: ProviderKind::Libvirt,
        node_id: node_id.to_owned(),
        node_name: String::new(),
        backend_ref: format!("vm-{name}"),
        state: MachineState::Running,
        resources: Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        packs: Vec::new(),
        ip_address: None,
        notes: String::new(),
        shared: false,
        imported: false,
        created_at: now,
        expires_at: None,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: now,
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::normal(),
        network_error: None,
        stats: None,
        active_consoles: Vec::new(),
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
        iso_boot: false,
        attached_media: Vec::new(),
        hardware: None,
        visibility: lab_core::MachineVisibility::Private,
        group_id: None,
        group_name: None,
        tags: Vec::new(),
        shares: Vec::new(),
        can_control: true,
    }
}

/// The real filesystem, reporting a fixed number of free bytes (`self.0`) everywhere.
pub struct TightFs(pub u64);

impl Fs for TightFs {
    fn is_dir(&self, p: &Path) -> bool {
        RealFs.is_dir(p)
    }
    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }
    fn dev(&self, p: &Path) -> Option<u64> {
        RealFs.dev(p)
    }
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)> {
        RealFs.statvfs(p).map(|(t, _)| (t, self.0))
    }
    fn writable(&self, p: &Path) -> bool {
        RealFs.writable(p)
    }
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        RealFs.canonicalize(p)
    }
    fn mounts(&self) -> Option<Vec<MountEntry>> {
        RealFs.mounts()
    }
    fn read_to_string(&self, p: &Path) -> Option<String> {
        RealFs.read_to_string(p)
    }
    fn read_dir_names(&self, p: &Path) -> Vec<String> {
        RealFs.read_dir_names(p)
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(p)
    }
}

/// RAII wrapper around a spawned Tokio task that aborts it when dropped.
pub struct AbortOnDrop(pub tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Build a [`NodeCapacity`] fixture for multi-node scheduler and admission tests.
pub fn node_capacity(
    hostname: &str,
    mem_total_mib: u64,
    mem_avail_mib: u64,
    disk_free_gib: u64,
    cached_images: Vec<String>,
) -> NodeCapacity {
    NodeCapacity {
        hostname: hostname.into(),
        memory_total_mib: mem_total_mib,
        memory_available_mib: mem_avail_mib,
        memory_reserved_mib: 4_096,
        disk_total_gib: 1_000,
        disk_free_gib,
        cpu_threads: 16,
        max_vms: 0,
        running_vms: 0,
        cached_images,
        ..NodeCapacity::default()
    }
}

/// Two-node `TestApp` (`node-a` and `node-b`) backed by independent [`FakeProvider`] instances.
pub struct TwoNodeEnv {
    pub app: TestApp,
    pub provider_a: Arc<FakeProvider>,
    pub provider_b: Arc<FakeProvider>,
    pub handle_a: Arc<NodeHandle>,
    pub handle_b: Arc<NodeHandle>,
}

/// Assemble a [`TwoNodeEnv`] with optional per-node capacities and archive directory.
pub async fn two_node_env(
    cap_a: Option<NodeCapacity>,
    cap_b: Option<NodeCapacity>,
    seed_local_node: bool,
) -> TwoNodeEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = crate::db::TestDb::create().await.expect("create test db");
    let archive_dir = dir.path().join("archive");
    std::fs::create_dir_all(&archive_dir).expect("create archive dir");
    let reserve_mib = if cap_a.is_some() || cap_b.is_some() {
        4_096
    } else {
        Config::default().memory_reserve_mib
    };
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        archive_dir: Some(archive_dir),
        memory_reserve_mib: reserve_mib,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    if seed_local_node {
        crate::db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
            .await
            .expect("seed local node");
    }
    let (_, hash_a) = crate::api::nodes::generate_node_token();
    let (_, hash_b) = crate::api::nodes::generate_node_token();
    crate::db::ensure_static_node(
        &pool,
        "node-a",
        "KVM Alpha",
        ProviderKind::Libvirt,
        &hash_a,
        None,
        config.memory_reserve_mib,
    )
    .await
    .expect("seed node-a");
    crate::db::ensure_static_node(
        &pool,
        "node-b",
        "KVM Beta",
        ProviderKind::Libvirt,
        &hash_b,
        None,
        config.memory_reserve_mib,
    )
    .await
    .expect("seed node-b");

    let provider_a = Arc::new(FakeProvider::new());
    let provider_b = Arc::new(FakeProvider::new());
    let handle_a = Arc::new(NodeHandle::local(
        "node-a",
        "KVM Alpha",
        provider_a.clone(),
        config.memory_reserve_mib,
    ));
    let handle_b = Arc::new(NodeHandle::local(
        "node-b",
        "KVM Beta",
        provider_b.clone(),
        config.memory_reserve_mib,
    ));
    if let Some(c) = cap_a {
        handle_a.set_local_capacity(Some(c));
    }
    if let Some(c) = cap_b {
        handle_b.set_local_capacity(Some(c));
    }

    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(handle_a.clone());
    nodes.register(handle_b.clone());

    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db: pool,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .expect("app state");
    crate::lifecycle::init(&state)
        .await
        .expect("lifecycle settings");
    let router = crate::app(state.clone());
    let app = TestApp::from_parts_with_db(state, provider_a.clone(), probe, router, dir, test_db);
    TwoNodeEnv {
        app,
        provider_a,
        provider_b,
        handle_a,
        handle_b,
    }
}

/// Loopback mock `guacd` server for testing lazy `TcpBridge` console tunnels.
pub struct MockGuacd {
    pub addr: String,
    pub bridge_echo: Option<tokio::sync::oneshot::Receiver<String>>,
    _task: AbortOnDrop,
}

/// Spawn a mock `guacd` TCP server that executes `select` -> `args` -> `connect`, dials the
/// `hostname:port` provided by `labd`'s `TcpBridge`, writes `probe`, captures the echoed response
/// onto `bridge_echo`, writes `5.ready,7.test-id;`, and keeps the socket open until EOF or drop.
pub async fn spawn_mock_guacd_bridge(probe: &'static [u8]) -> MockGuacd {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock guacd");
    let addr = listener.local_addr().expect("mock guacd addr").to_string();
    let (echo_tx, echo_rx) = tokio::sync::oneshot::channel::<String>();

    let task = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = vec![0u8; 4096];
        let Ok(n) = sock.read(&mut buf).await else {
            return;
        };
        assert!(
            String::from_utf8_lossy(&buf[..n]).contains("select"),
            "expected guacamole select instruction"
        );
        if sock.write_all(b"4.args,8.hostname,4.port;").await.is_err() {
            return;
        }

        let mut connect_buf = String::new();
        while !connect_buf.contains("7.connect,") {
            let Ok(n) = sock.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            connect_buf.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let after = connect_buf
            .split("7.connect,")
            .nth(1)
            .expect("connect args");
        let parts: Vec<&str> = after
            .split(';')
            .next()
            .expect("connect terminator")
            .split(',')
            .collect();
        let host = parts[0].split_once('.').expect("host arg").1;
        let port: u16 = parts[1]
            .split_once('.')
            .expect("port arg")
            .1
            .parse()
            .expect("port u16");

        let mut bridge_sock = tokio::net::TcpStream::connect((host, port))
            .await
            .expect("dial TcpBridge");
        bridge_sock.write_all(probe).await.expect("write probe");
        let mut resp = [0u8; 128];
        let n = bridge_sock.read(&mut resp).await.expect("read bridge echo");
        let _ = echo_tx.send(String::from_utf8_lossy(&resp[..n]).into_owned());

        let _ = sock.write_all(b"5.ready,7.test-id;").await;
        // Hold the socket open deterministically until the tunnel closes or MockGuacd drops.
        while let Ok(n) = sock.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });

    MockGuacd {
        addr,
        bridge_echo: Some(echo_rx),
        _task: AbortOnDrop(task),
    }
}

/// Return `true` if `bin` is available on `PATH`.
///
/// Panics when `CI` is set to a truthy value so missing host tools cannot silently turn CI green.
pub fn require_host_tool(bin: &str) -> bool {
    if which::which(bin).is_ok() {
        return true;
    }
    let in_ci = std::env::var("CI")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    assert!(
        !in_ci,
        "required host tool `{bin}` is missing while CI is set"
    );
    false
}
