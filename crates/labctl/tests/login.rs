//! Integration tests for `labctl login <url>`: verifies `/api/me` and writes a mode `0600`
//! config file (and refuses to write on invalid credentials).

use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser as _;
use lab_core::TokenScope;
use labctl::cli::{Cli, run};
use labd::auth::CompositeAuth;
use labd::capacity::FixedProbe;
use labd::config::Config;
use labd::db;
use labd::images::FakeImages;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::test_support::{FakeProvider, roomy_host};
use labd::{AppState, Deps};
use tokio::net::TcpListener;

#[tokio::test]
async fn labctl_login_verifies_me_and_writes_0600_config() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(
        &pool,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let (alice, _) = db::upsert_user(&pool, "alice@example.com", "Alice")
        .await
        .unwrap();
    let (_, secret) = db::create_token(
        &pool,
        alice.id,
        "cli-login-test",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();

    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        Arc::new(FakeProvider::new()),
        config.memory_reserve_mib,
    )));
    let state = AppState::try_new(Deps {
        config,
        db: pool,
        nodes,
        auth: Arc::new(CompositeAuth::new(test_db.pool.clone(), None)),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    labd::lifecycle::init(&state).await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            labd::app(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let cfg_path = dir.path().join("labctl-cfg").join("config.toml");

    // 1. Bad token fails and does NOT create config file.
    let bad_cli = Cli::try_parse_from([
        "labctl",
        "--token",
        "lab_00000000_wrong",
        "login",
        &format!("http://{addr}"),
        "--config",
        cfg_path.to_str().unwrap(),
    ])
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    assert_eq!(run(bad_cli, &mut out, &mut err).await, 1);
    assert!(!cfg_path.exists());

    // 2. Valid token verifies `/api/me` and writes 0600 config.toml.
    let ok_cli = Cli::try_parse_from([
        "labctl",
        "--token",
        &secret,
        "login",
        &format!("http://{addr}"),
        "--config",
        cfg_path.to_str().unwrap(),
    ])
    .unwrap();
    let mut out2 = Vec::new();
    let mut err2 = Vec::new();
    assert_eq!(
        run(ok_cli, &mut out2, &mut err2).await,
        0,
        "stderr: {}",
        String::from_utf8_lossy(&err2)
    );
    let stdout = String::from_utf8(out2).unwrap();
    assert!(stdout.contains("alice@example.com"), "{stdout}");
    assert!(cfg_path.is_file());
    let written = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        written.contains(&format!("url = \"http://{addr}\"")),
        "{written}"
    );
    assert!(
        written.contains(&format!("token = \"{secret}\"")),
        "{written}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "labctl config must be mode 0600");
    }

    server.abort();
}
