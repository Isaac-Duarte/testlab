//! ADR-0006 Bearer-token auth-parity tests for `labctl`.
//!
//! 1. Verifies all 26 pruned human-only subcommands are absent from the CLI surface (and that
//!    `labctl login <machine>` is rejected as an invalid URL instead of calling
//!    `GET /api/machines/{id}/login`).
//! 2. Runs **every remaining API-backed `labctl` leaf subcommand** end-to-end against a real
//!    `CompositeAuth` `labd` instance (zero `DevUser` / `TEST_USER_HEADER` bypass) using minted
//!    PostgreSQL-backed Bearer API tokens (`Authorization: Bearer lab_...`) belonging to a
//!    non-admin Member — proving 100% of `labctl` works with scoped Bearer tokens and ZERO
//!    commands hit a `403` human-only route.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::CommandFactory as _;
use lab_core::{
    CreatePackProfileRequest, CreatePackRequest, CreateRunbookRequest, CustomIsoInfo, OsFamily,
    PackManifest, PackOsOverrides, ProviderKind, RunbookManifest, TokenScope,
};
use labd::auth::{AuthMethod, CompositeAuth, CurrentUser};
use labd::capacity::FixedProbe;
use labd::config::Config;
use labd::db;
use labd::images::store::insert_image;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::test_support::roomy_host;
use labd::{AppState, Deps};
use tokio::net::TcpListener;

use super::*;

async fn run_labctl(url: &str, token: &str, args: &[&str]) -> Out {
    let argv = ["labctl", "--url", url, "--token", token]
        .into_iter()
        .chain(args.iter().copied());
    let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("args {args:?} failed: {e}"));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run(cli, &mut out, &mut err),
    )
    .await
    .unwrap_or_else(|_| panic!("`labctl {}` timed out after 15s", args.join(" ")));
    Out {
        code,
        stdout: String::from_utf8(out).unwrap(),
        stderr: String::from_utf8(err).unwrap(),
    }
}

/// Recursively collect every non-hidden leaf command path from `clap` (e.g. `"node inspect"`,
/// `"software install"`, `"me"`).
fn collect_leaf_commands(cmd: &clap::Command, prefix: &str, out: &mut BTreeSet<String>) {
    let subs: Vec<&clap::Command> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set() && s.get_name() != "help")
        .collect();
    if subs.is_empty() {
        if !prefix.is_empty() {
            out.insert(prefix.to_owned());
        }
        return;
    }
    for sub in subs {
        let next = if prefix.is_empty() {
            sub.get_name().to_owned()
        } else {
            format!("{prefix} {}", sub.get_name())
        };
        collect_leaf_commands(sub, &next, out);
    }
}

#[tokio::test]
async fn pruned_human_only_subcommands_are_absent_from_cli() {
    // 25 pruned subcommand paths that must no longer parse.
    let pruned: &[&[&str]] = &[
        &["archive", "vm-1"],
        &["restore", "vm-1"],
        &["node", "drain", "local"],
        &["node", "undrain", "local"],
        &["node", "drain-vms", "local"],
        &["node", "update", "local", "--name", "x"],
        &["node", "revoke", "local"],
        &["node", "remove", "local"],
        &["node", "warm-cache", "local", "img"],
        &["node", "token", "create"],
        &["node", "token", "list"],
        &[
            "node",
            "token",
            "revoke",
            "00000000-0000-4000-8000-000000000000",
        ],
        &["image", "add", "win11-24h2", "/tmp/win.iso"],
        &["image", "upload", "win11-24h2", "/tmp/win.iso"],
        &["image", "download", "virtio-win"],
        &["image", "build", "win11-24h2"],
        &["image", "delete", "img-1"],
        &["image", "backup", "img-1"],
        &["image", "backups"],
        &["image", "restore", "/var/lib/testlab/archive/img"],
        &["image", "log", "12345678"],
        &["pack", "import", "test.pack.toml"],
        &["pack", "export", "sample-pack"],
        &["pack", "sync"],
        &[
            "pack",
            "upload-artifact",
            "sample-pack",
            "linux",
            "/tmp/a.bin",
        ],
    ];
    for args in pruned {
        let argv = std::iter::once("labctl").chain(args.iter().copied());
        assert!(
            Cli::try_parse_from(argv).is_err(),
            "pruned human-only command `labctl {}` must not parse",
            args.join(" ")
        );
    }

    // 26th pruned mode: `labctl login <machine>` is now purely CLI login (`<URL>`), so passing a
    // machine name is rejected locally as an invalid URL without calling `/api/machines/{id}/login`.
    let cli = Cli::try_parse_from(["labctl", "login", "my-vm"]).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(cli, &mut out, &mut err).await;
    assert_eq!(code, 1);
    let stderr = String::from_utf8(err).unwrap();
    assert!(
        stderr.contains("Invalid Testlab URL"),
        "expected invalid URL error for `labctl login my-vm`, got: {stderr}"
    );
}

#[tokio::test]
async fn every_api_backed_labctl_command_works_with_scoped_bearer_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ready_timeout_secs: 0,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();
    db::ensure_static_node(
        &pool,
        "local-2",
        "Local 2",
        ProviderKind::Libvirt,
        "parity-local-2-token-hash",
        None,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();

    // First user is Admin (used ONLY to seed test pack/profile/runbook fixtures in-process).
    let (admin, _) = db::upsert_user(&pool, "admin@example.com", "Admin")
        .await
        .unwrap();
    // Second user is a regular non-admin Member: proves ZERO remaining `labctl` commands require
    // either a human session OR admin privileges.
    let (member, _) = db::upsert_user(&pool, "member@example.com", "Member")
        .await
        .unwrap();

    let (_, read_token) = db::create_token(
        &pool,
        member.id,
        "parity-read",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, vm_token) = db::create_token(
        &pool,
        member.id,
        "parity-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, packs_token) = db::create_token(
        &pool,
        member.id,
        "parity-packs",
        &[TokenScope::Read, TokenScope::Packs],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, guest_token) = db::create_token(
        &pool,
        member.id,
        "parity-guest",
        &[TokenScope::Read, TokenScope::Guest],
        None,
        None,
    )
    .await
    .unwrap();

    let provider = Arc::new(FakeProvider::new());
    provider.set_wifi_adapters(vec![lab_core::HostWifiAdapter {
        id: "1-9".into(),
        vendor_id: "35bc".into(),
        product_id: "0108".into(),
        label: "Realtek 802.11ax WLAN Adapter".into(),
        interface_name: Some("wlan1".into()),
        bus: 1,
        device: 11,
        speed_mbps: Some(480),
        attached_domain: None,
    }]);
    // Hook Linux script execution for software pack + runbook + log staging + clipboard/ui-tree.
    {
        let installed = Arc::new(AtomicBool::new(false));
        let prov = Arc::clone(&provider);
        *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |program, args| {
            let ok = |s: String| {
                Some(ExecOutput {
                    exit_code: 0,
                    stdout: s,
                    stderr: String::new(),
                })
            };
            let joined = format!("{program} {}", args.join(" "));
            if joined.contains(labd::images::custom::LINUX_GENERALIZE_MARKER) {
                return None;
            }
            if joined.contains("loginctl") {
                return ok("UNLOCKED=1;LOCKED=0;GREETER=0\n".into());
            }
            // Staging pack log files on Linux (`GuestScriptRunner::collect_logs`).
            if joined.contains("testlab-stage") || joined.contains("sample-pack") {
                prov.guest_files.lock().unwrap().insert(
                    "/tmp/testlab-stage/f-0001.bin".to_owned(),
                    b"2026-12-12 INFO sample-pack ok\n".to_vec(),
                );
                return ok(
                    r#"[{"staged":"/tmp/testlab-stage/f-0001.bin","source":"/var/log/sample-pack/app.log","size":31,"copied":31,"truncated":false,"error":null}]"#
                        .into(),
                );
            }
            // Let GuestScriptRunner's `chmod 0600` / `mkdir -p` / cleanup steps succeed without
            // falling through to the previous pushed script.sh.
            if joined.contains("chmod 0600") || joined.contains("chmod 600") {
                return ok(String::new());
            }
            if !joined.contains("script.sh") {
                return None;
            }
            // Check latest pushed script.sh inside the guest.
            let pushed = latest_pushed_script(&prov, "script.sh");
            dispatch_pack_hook(
                &pushed,
                &installed,
                r#"{"state":"installed","healthy":true,"version":"1.0.0","summary":"ok"}"#,
                "runbook ok\n",
            )
        }));
    }

    let provider_2 = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider.clone() as Arc<dyn lab_core::Provider>,
        config.memory_reserve_mib,
    )));
    nodes.register(Arc::new(NodeHandle::local(
        "local-2",
        "Local 2",
        provider_2 as Arc<dyn lab_core::Provider>,
        config.memory_reserve_mib,
    )));
    let lib = ImageLibrary::new(Catalog::embedded().clone(), dir.path().to_owned());
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        // Real production CompositeAuth — no DevUser / TEST_USER_HEADER bypass!
        auth: Arc::new(CompositeAuth::new(pool.clone())),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(lib),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    labd::lifecycle::init(&state).await.unwrap();

    // Seed a ready golden image so `create` and `make-image` run end-to-end against ImageLibrary.
    let golden_dir = dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let golden_path = golden_dir.join("ubuntu-24.04-server.qcow2");
    std::fs::write(&golden_path, b"qcow2-stub").unwrap();
    insert_image(
        &state.db,
        &ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "Ubuntu Server 24.04".into(),
                path: golden_path.to_string_lossy().into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(10),
                sha256: None,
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
        },
    )
    .await
    .unwrap();

    // Seed a ready custom ISO so `labctl media attach` / `eject` run end-to-end.
    let iso_dir = dir.path().join("images/iso");
    std::fs::create_dir_all(&iso_dir).unwrap();
    let iso_path = iso_dir.join("parity.iso");
    std::fs::write(&iso_path, b"iso-stub").unwrap();
    insert_image(
        &state.db,
        &ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "custom".into(),
                kind: ImageKind::Iso,
                name: "Parity ISO".into(),
                path: iso_path.to_string_lossy().into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(8),
                sha256: Some("00".repeat(32)),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: Some(CustomIsoInfo {
                    description: "Auth parity test ISO".into(),
                    os: OsFamily::Linux,
                    created_by: admin.id,
                    created_by_login: admin.login.clone(),
                }),
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    // Seed one Linux pack, one pack profile, and one runbook in-process as an admin human session.
    let admin_human = CurrentUser(
        admin,
        AuthMethod::LocalSession {
            session_id: Uuid::new_v4(),
        },
        None,
    );
    let pack_manifest: PackManifest = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "slug": "sample-pack",
        "name": "Sample Pack",
        "category": "monitoring",
        "params": [
            { "key": "env", "label": "Env", "kind": "string", "required": true, "member_visible": true }
        ],
        "actions": [
            {
                "slug": "ping",
                "label": "Ping",
                "os": { "linux": { "shell": "sh", "script": "# HOOK=ACTION\necho ok" } }
            }
        ],
        "os": {
            "linux": {
                "mode": "automatic",
                "shell": "sh",
                "install": { "script": "# HOOK=INSTALL\necho ok" },
                "health_check": { "script": "# HOOK=CHECK\necho ok" },
                "uninstall": { "script": "# HOOK=UNINSTALL\necho ok" },
                "logs": { "paths": [{ "root": "/var/log/sample-pack", "extensions": [".log"] }] }
            }
        }
    }))
    .unwrap();
    let pack = labd::services::packs::create_pack(
        &state,
        &admin_human,
        &CreatePackRequest {
            manifest: pack_manifest,
            scope: None,
            visibility: None,
            allowed_roles: None,
            allowed_group_ids: None,
            shared_user_ids: None,
        },
    )
    .await
    .unwrap();

    let mut params = BTreeMap::new();
    params.insert("env".to_owned(), serde_json::json!("staging"));
    labd::services::packs::create_profile(
        &state,
        &admin_human,
        &CreatePackProfileRequest {
            pack_id: pack.id,
            name: "staging".into(),
            params,
            secrets: BTreeMap::new(),
            os_overrides: PackOsOverrides::default(),
            help_overrides: BTreeMap::new(),
            scope: None,
            visibility: None,
            allowed_roles: None,
            allowed_group_ids: None,
            shared_user_ids: None,
        },
    )
    .await
    .unwrap();

    let rb_manifest: RunbookManifest = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "slug": "diag-check",
        "name": "Diag Check",
        "category": "diagnostics",
        "os": { "linux": { "shell": "sh", "script": "# HOOK=RUNBOOK\necho ok" } }
    }))
    .unwrap();
    labd::services::runbooks::create_runbook(
        &state,
        &admin_human,
        &CreateRunbookRequest {
            manifest: rb_manifest,
            secrets: BTreeMap::new(),
            scope: None,
            visibility: None,
            allowed_roles: None,
            allowed_group_ids: None,
            shared_user_ids: None,
        },
    )
    .await
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _server = ServerGuard(tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            labd::app(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    }));
    let url = format!("http://{addr}");

    let mut exercised = BTreeSet::<String>::new();
    let assert_ok = |leaf: &str, o: &Out, set: &mut BTreeSet<String>| {
        assert!(
            !o.stderr.contains("API tokens cannot access this endpoint")
                && !o.stderr.contains("human session"),
            "`labctl {leaf}` hit a human-only 403 route! stderr: {}",
            o.stderr
        );
        assert_eq!(
            o.code, 0,
            "`labctl {leaf}` failed (code {}): stdout={} stderr={}",
            o.code, o.stdout, o.stderr
        );
        set.insert(leaf.to_owned());
    };

    // --- Scope enforcement sanity check (proves CompositeAuth is really active) ---
    let unauth = run_labctl(&url, "lab_invalid_token", &["me"]).await;
    assert_eq!(unauth.code, 1);

    // --- `lab:read` commands ---
    let login_cfg = dir.path().join("login-cfg.toml");
    let o = run_labctl(
        &url,
        &read_token,
        &["login", &url, "--config", login_cfg.to_str().unwrap()],
    )
    .await;
    assert_ok("login", &o, &mut exercised);

    for (leaf, args) in [
        ("me", &["me"][..]),
        ("groups", &["groups"][..]),
        ("capacity", &["capacity"][..]),
        ("nodes", &["nodes"][..]),
        ("node list", &["node", "list"][..]),
        ("node inspect", &["node", "inspect", "local"][..]),
        ("node metrics", &["node", "metrics", "local"][..]),
        ("node updates", &["node", "updates"][..]),
        ("catalog", &["catalog"][..]),
        ("images", &["images"][..]),
        ("jobs", &["jobs"][..]),
        ("net-conditions", &["net-conditions"][..]),
        ("machines", &["machines"][..]),
        ("pack list", &["pack", "list"][..]),
        ("pack inspect", &["pack", "inspect", "sample-pack"][..]),
        ("pack-profile list", &["pack-profile", "list"][..]),
        (
            "pack-profile inspect",
            &["pack-profile", "inspect", "staging"][..],
        ),
        ("runbook list", &["runbook", "list"][..]),
    ] {
        let o = run_labctl(&url, &read_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    // --- `lab:vm` commands (create, lifecycle, network, snapshots, clone, make-image) ---
    let o = run_labctl(
        &url,
        &vm_token,
        &[
            "create",
            "parity-vm",
            "--os",
            "ubuntu-24.04-server",
            "--node",
            "local",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_ok("create", &o, &mut exercised);

    // Verify `lab:read` token is properly scope-blocked on `lab:vm` and `lab:guest` mutations.
    let denied_vm = run_labctl(&url, &read_token, &["stop", "parity-vm"]).await;
    assert_eq!(denied_vm.code, 1);
    assert!(
        denied_vm.stderr.contains("lacks required scope 'lab:vm'"),
        "expected scope error, got: {}",
        denied_vm.stderr
    );
    let denied_guest =
        run_labctl(&url, &read_token, &["exec", "parity-vm", "--", "/bin/true"]).await;
    assert_eq!(denied_guest.code, 1);
    assert!(
        denied_guest
            .stderr
            .contains("lacks required scope 'lab:guest'"),
        "expected scope error, got: {}",
        denied_guest.stderr
    );

    // Per-machine `lab:read` commands.
    for (leaf, args) in [
        ("machine", &["machine", "parity-vm"][..]),
        ("metrics", &["metrics", "parity-vm"][..]),
        ("media list", &["media", "list", "parity-vm"][..]),
        ("recordings", &["recordings", "parity-vm"][..]),
        (
            "wait-guest",
            &["wait-guest", "parity-vm", "--timeout", "5"][..],
        ),
        ("software list", &["software", "list", "parity-vm"][..]),
        ("thermal presets", &["thermal", "presets"][..]),
        ("thermal get", &["thermal", "get", "parity-vm"][..]),
        ("battery presets", &["battery", "presets"][..]),
        ("battery get", &["battery", "get", "parity-vm"][..]),
    ] {
        let o = run_labctl(&url, &read_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    // `lab:vm` per-machine mutations.
    for (leaf, args) in [
        ("net", &["net", "parity-vm", "offline"][..]),
        ("extend", &["extend", "parity-vm", "7d"][..]),
        ("keep-running", &["keep-running", "parity-vm", "on"][..]),
        ("snapshot", &["snapshot", "parity-vm", "s1", "--wait"][..]),
        ("revert", &["revert", "parity-vm", "s1", "--wait"][..]),
        (
            "clone",
            &[
                "clone",
                "parity-vm",
                "parity-fork",
                "--snapshot",
                "s1",
                "--wait",
            ][..],
        ),
        (
            "make-image",
            &["make-image", "parity-vm", "Parity Base", "--wait"][..],
        ),
        ("hibernate", &["hibernate", "parity-vm"][..]),
        ("start", &["start", "parity-vm"][..]),
        ("reboot", &["reboot", "parity-vm"][..]),
        (
            "media attach",
            &["media", "attach", "parity-vm", "Parity ISO", "--wait"][..],
        ),
        ("media eject", &["media", "eject", "parity-vm"][..]),
    ] {
        let o = run_labctl(&url, &vm_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    // --- `lab:packs` commands ---
    let log_zip = dir.path().join("pack-logs.zip");
    for (leaf, args) in [
        (
            "software install",
            &["software", "install", "parity-vm", "sample-pack"][..],
        ),
        (
            "software check",
            &["software", "check", "parity-vm", "sample-pack"][..],
        ),
        (
            "software action",
            &["software", "action", "parity-vm", "sample-pack", "ping"][..],
        ),
        (
            "software logs",
            &[
                "software",
                "logs",
                "parity-vm",
                "sample-pack",
                "-o",
                log_zip.to_str().unwrap(),
            ][..],
        ),
        (
            "runbook run",
            &["runbook", "run", "parity-vm", "diag-check"][..],
        ),
        (
            "software uninstall",
            &["software", "uninstall", "parity-vm", "sample-pack"][..],
        ),
    ] {
        let o = run_labctl(&url, &packs_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    // --- `lab:guest` commands ---
    let shot_path = dir.path().join("shot.png");
    let push_src = dir.path().join("push.txt");
    std::fs::write(&push_src, b"bearer-cp-test").unwrap();
    let pull_dst = dir.path().join("pull.txt");
    for (leaf, args) in [
        ("exec", &["exec", "parity-vm", "--", "/bin/echo", "hi"][..]),
        (
            "screenshot",
            &["screenshot", "parity-vm", "-o", shot_path.to_str().unwrap()][..],
        ),
        (
            "cp",
            &[
                "cp",
                push_src.to_str().unwrap(),
                "parity-vm:/tmp/parity.txt",
            ][..],
        ),
        (
            "cp",
            &[
                "cp",
                "parity-vm:/tmp/parity.txt",
                pull_dst.to_str().unwrap(),
            ][..],
        ),
        ("unlock", &["unlock", "parity-vm"][..]),
        ("send-keys", &["send-keys", "parity-vm", "Enter"][..]),
        ("mouse", &["mouse", "parity-vm", "click", "0", "0"][..]),
    ] {
        let o = run_labctl(&url, &guest_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    // Linux `ui-tree` and `clipboard` run base64-encoded interactive session wrappers; stub their
    // guest responses explicitly just like `labd::tests::guest_ops`.
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: "TESTLAB_UITREE_JSON:{\"windows\":[],\"elements\":[],\"truncated\":false}\n"
                .into(),
            stderr: String::new(),
        })
    }));
    let o = run_labctl(&url, &guest_token, &["ui-tree", "parity-vm"]).await;
    assert_ok("ui-tree", &o, &mut exercised);

    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: "TESTLAB_CLIP_B64:aGVsbG8=\n".into(),
            stderr: String::new(),
        })
    }));
    for (leaf, args) in [
        (
            "clipboard set",
            &["clipboard", "parity-vm", "set", "hello"][..],
        ),
        ("clipboard get", &["clipboard", "parity-vm", "get"][..]),
    ] {
        let o = run_labctl(&url, &guest_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }
    *provider.exec_handler.lock().unwrap() = None;

    // --- Remaining `lab:vm` lifecycle commands: stop, thermal, resize, rename, delete ---
    let o = run_labctl(&url, &vm_token, &["stop", "parity-vm", "--force"]).await;
    assert_ok("stop", &o, &mut exercised);

    for (leaf, args) in [
        (
            "thermal enable",
            &["thermal", "enable", "parity-vm", "--preset", "normal"][..],
        ),
        (
            "thermal preset",
            &["thermal", "preset", "parity-vm", "warm"][..],
        ),
        (
            "thermal set",
            &["thermal", "set", "parity-vm", "cpu", "--temp", "84"][..],
        ),
        ("thermal disable", &["thermal", "disable", "parity-vm"][..]),
        (
            "battery set",
            &[
                "battery",
                "set",
                "parity-vm",
                "--enable",
                "--preset",
                "healthy_ac",
            ][..],
        ),
        (
            "battery update",
            &[
                "battery",
                "update",
                "parity-vm",
                "--charge",
                "65",
                "--health",
                "58",
                "--cycles",
                "920",
            ][..],
        ),
        (
            "battery set",
            &["battery", "set", "parity-vm", "--disable"][..],
        ),
    ] {
        let o = run_labctl(&url, &vm_token, args).await;
        assert_ok(leaf, &o, &mut exercised);
    }

    let o = run_labctl(&url, &read_token, &["wifi", "adapters"]).await;
    assert_ok("wifi adapters", &o, &mut exercised);

    let o = run_labctl(&url, &read_token, &["wifi", "get", "parity-vm"]).await;
    assert_ok("wifi get", &o, &mut exercised);

    let o = run_labctl(
        &url,
        &vm_token,
        &["wifi", "attach", "parity-vm", "--adapter", "1-9"],
    )
    .await;
    assert_ok("wifi attach", &o, &mut exercised);

    let o = run_labctl(&url, &vm_token, &["wifi", "detach", "parity-vm"]).await;
    assert_ok("wifi detach", &o, &mut exercised);

    let o = run_labctl(
        &url,
        &vm_token,
        &["resize", "parity-vm", "--cpus", "3", "--wait"],
    )
    .await;
    assert_ok("resize", &o, &mut exercised);

    let o = run_labctl(
        &url,
        &vm_token,
        &["rename", "parity-vm", "parity-vm-renamed"],
    )
    .await;
    assert_ok("rename", &o, &mut exercised);

    let o = run_labctl(
        &url,
        &vm_token,
        &["move", "parity-vm-renamed", "--node", "local-2"],
    )
    .await;
    assert_ok("move", &o, &mut exercised);

    let o = run_labctl(
        &url,
        &vm_token,
        &["delete", "parity-vm-renamed", "--yes", "--wait"],
    )
    .await;
    assert_ok("delete", &o, &mut exercised);

    // Exhaustiveness guard: EVERY non-local leaf command in `Cli::command()` must have been
    // exercised against `CompositeAuth` above, so future CLI additions can never drift into 403.
    let mut all_leaves = BTreeSet::new();
    collect_leaf_commands(&Cli::command(), "", &mut all_leaves);
    assert!(
        all_leaves.remove("mcp"),
        "expected local command `mcp` in CLI"
    );
    assert_eq!(
        exercised, all_leaves,
        "every API-backed labctl leaf command must be verified against CompositeAuth Bearer tokens"
    );
}

#[tokio::test]
async fn battery_endpoints_enforce_scoped_bearer_token_permissions() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ready_timeout_secs: 0,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();

    let (_admin, _) = db::upsert_user(&pool, "admin@example.com", "Admin")
        .await
        .unwrap();
    let (member, _) = db::upsert_user(&pool, "member@example.com", "Member")
        .await
        .unwrap();
    let (_, read_token) = db::create_token(
        &pool,
        member.id,
        "battery-parity-read",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, vm_token) = db::create_token(
        &pool,
        member.id,
        "battery-parity-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, guest_token) = db::create_token(
        &pool,
        member.id,
        "battery-parity-guest",
        &[TokenScope::Guest],
        None,
        None,
    )
    .await
    .unwrap();

    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider as Arc<dyn lab_core::Provider>,
        config.memory_reserve_mib,
    )));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(CompositeAuth::new(pool.clone())),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(labd::images::FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    let router = labd::app(state.clone());

    let call_api =
        |token: &str, method: &'static str, uri: String, body: Option<serde_json::Value>| {
            let router = router.clone();
            let auth = format!("Bearer {token}");
            async move {
                let b = Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("authorization", auth);
                let req = match body {
                    Some(v) => b
                        .header("content-type", "application/json")
                        .body(Body::from(v.to_string()))
                        .unwrap(),
                    None => b.body(Body::empty()).unwrap(),
                };
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let val: serde_json::Value =
                    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                (status, val)
            }
        };

    // Create a machine with battery enabled via `lab:vm` token.
    let (s, created) = call_api(
        &vm_token,
        "POST",
        "/api/machines".into(),
        Some(serde_json::json!({
            "name": "battery-parity-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false,
            "battery": { "enabled": true, "preset": "healthy_ac" }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap().to_owned();
    let job_id: uuid::Uuid = created["job"]["id"].as_str().unwrap().parse().unwrap();
    for _ in 0..200 {
        let j = db::get_job(&pool, job_id).await.unwrap().unwrap();
        if matches!(
            j.state,
            lab_core::JobState::Succeeded
                | lab_core::JobState::Failed
                | lab_core::JobState::Cancelled
        ) {
            assert_eq!(j.state, lab_core::JobState::Succeeded, "{j:?}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // `lab:read` succeeds on GET endpoints, is scope-blocked (403) on PUT/PATCH.
    let (s, presets) = call_api(&read_token, "GET", "/api/battery-presets".into(), None).await;
    assert_eq!(s, StatusCode::OK, "{presets}");
    assert_eq!(presets["available"], true);

    let (s, current) = call_api(
        &read_token,
        "GET",
        format!("/api/machines/{id}/battery"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{current}");
    assert_eq!(current["hardware_attached"], true);

    let (s, _) = call_api(
        &read_token,
        "PUT",
        format!("/api/machines/{id}/battery"),
        Some(serde_json::json!({ "enabled": true, "preset": "low" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = call_api(
        &read_token,
        "PATCH",
        format!("/api/machines/{id}/battery"),
        Some(serde_json::json!({ "charge_percent": 33.0 })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // `lab:guest` is blocked on all battery endpoints.
    let (s, _) = call_api(&guest_token, "GET", "/api/battery-presets".into(), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call_api(
        &guest_token,
        "GET",
        format!("/api/machines/{id}/battery"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // `lab:vm` succeeds on live PATCH and PUT updates.
    let (s, patched) = call_api(
        &vm_token,
        "PATCH",
        format!("/api/machines/{id}/battery"),
        Some(serde_json::json!({ "charge_percent": 55.0, "ac_online": false, "state": "discharging" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["config"]["charge_percent"], 55.0);

    let (s, updated) = call_api(
        &vm_token,
        "PUT",
        format!("/api/machines/{id}/battery"),
        Some(serde_json::json!({ "enabled": true, "preset": "degraded" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{updated}");
    assert_eq!(updated["health_percent"], 58.0);
}

#[tokio::test]
async fn wifi_endpoints_enforce_scoped_bearer_token_permissions_and_redaction() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ready_timeout_secs: 0,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();

    let (admin, _) = db::upsert_user(&pool, "admin@example.com", "Admin")
        .await
        .unwrap();
    let (member, _) = db::upsert_user(&pool, "member@example.com", "Member")
        .await
        .unwrap();
    let (viewer, _) = db::upsert_user(&pool, "viewer@example.com", "Viewer")
        .await
        .unwrap();
    db::update_user(&pool, viewer.id, &lab_core::Role::Viewer, &viewer.quota)
        .await
        .unwrap();

    let (_, admin_vm_token) = db::create_token(
        &pool,
        admin.id,
        "wifi-admin-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, member_read_token) = db::create_token(
        &pool,
        member.id,
        "wifi-member-read",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, member_vm_token) = db::create_token(
        &pool,
        member.id,
        "wifi-member-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, member_guest_token) = db::create_token(
        &pool,
        member.id,
        "wifi-member-guest",
        &[TokenScope::Guest],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, prefix_token) = db::create_token(
        &pool,
        member.id,
        "wifi-prefix-vm",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ci-"),
        None,
    )
    .await
    .unwrap();
    let (_, viewer_vm_token) = db::create_token(
        &pool,
        viewer.id,
        "wifi-viewer-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    let provider = Arc::new(FakeProvider::new());
    provider.set_wifi_adapters(vec![lab_core::HostWifiAdapter {
        id: "1-9".into(),
        vendor_id: "35bc".into(),
        product_id: "0108".into(),
        label: "Realtek 802.11ax WLAN Adapter".into(),
        interface_name: Some("wlan1".into()),
        bus: 1,
        device: 11,
        speed_mbps: Some(480),
        attached_domain: None,
    }]);
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider as Arc<dyn lab_core::Provider>,
        config.memory_reserve_mib,
    )));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(CompositeAuth::new(pool.clone())),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(labd::images::FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    let router = labd::app(state.clone());

    let call_api =
        |token: &str, method: &'static str, uri: String, body: Option<serde_json::Value>| {
            let router = router.clone();
            let auth = format!("Bearer {token}");
            async move {
                let b = Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("authorization", auth);
                let req = match body {
                    Some(v) => b
                        .header("content-type", "application/json")
                        .body(Body::from(v.to_string()))
                        .unwrap(),
                    None => b.body(Body::empty()).unwrap(),
                };
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let val: serde_json::Value =
                    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                (status, val)
            }
        };

    // Admin creates a private VM with Wi-Fi attached.
    let (s, created_admin) = call_api(
        &admin_vm_token,
        "POST",
        "/api/machines".into(),
        Some(serde_json::json!({
            "name": "secret-admin-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "visibility": "private",
            "take_clean_snapshot": false,
            "wifi": true
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created_admin}");
    let admin_vm_id = created_admin["machine"]["id"].as_str().unwrap().to_owned();
    let job_id: uuid::Uuid = created_admin["job"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    for _ in 0..200 {
        let j = db::get_job(&pool, job_id).await.unwrap().unwrap();
        if matches!(
            j.state,
            lab_core::JobState::Succeeded
                | lab_core::JobState::Failed
                | lab_core::JobState::Cancelled
        ) {
            assert_eq!(j.state, lab_core::JobState::Succeeded, "{j:?}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Member creates a shared VM so we can test member permissions + redaction.
    let (s, created_member) = call_api(
        &member_vm_token,
        "POST",
        "/api/machines".into(),
        Some(serde_json::json!({
            "name": "member-box",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "visibility": "everyone",
            "take_clean_snapshot": false
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created_member}");
    let member_vm_id = created_member["machine"]["id"].as_str().unwrap().to_owned();
    let job_id: uuid::Uuid = created_member["job"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    for _ in 0..200 {
        let j = db::get_job(&pool, job_id).await.unwrap().unwrap();
        if matches!(
            j.state,
            lab_core::JobState::Succeeded
                | lab_core::JobState::Failed
                | lab_core::JobState::Cancelled
        ) {
            assert_eq!(j.state, lab_core::JobState::Succeeded, "{j:?}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Member calling GET /api/wifi-adapters sees the adapter unavailable, but NEVER sees
    // admin's private machine id/name or attached_domain.
    let (s, member_opts) =
        call_api(&member_read_token, "GET", "/api/wifi-adapters".into(), None).await;
    assert_eq!(s, StatusCode::OK, "{member_opts}");
    assert_eq!(member_opts["available"], false);
    assert!(member_opts["adapters"][0]["in_use_by_machine_id"].is_null());
    assert!(member_opts["adapters"][0]["in_use_by_machine_name"].is_null());
    assert!(member_opts["adapters"][0]["adapter"]["attached_domain"].is_null());

    // Member attempting to claim admin's leased adapter gets 409 without leaking "secret-admin-vm".
    let (s, conflict) = call_api(
        &member_vm_token,
        "PUT",
        format!("/api/machines/{member_vm_id}/wifi"),
        Some(serde_json::json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{conflict}");
    assert!(
        !conflict["message"]
            .as_str()
            .unwrap()
            .contains("secret-admin-vm"),
        "conflict message must not leak private machine name: {conflict}"
    );

    // `lab:read` succeeds on GET /machines/{id}/wifi, is scope-blocked (403) on PUT/DELETE.
    let (s, _) = call_api(
        &member_read_token,
        "GET",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call_api(
        &member_read_token,
        "PUT",
        format!("/api/machines/{member_vm_id}/wifi"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call_api(
        &member_read_token,
        "DELETE",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // `lab:guest` is blocked on all Wi-Fi routes.
    let (s, _) = call_api(
        &member_guest_token,
        "GET",
        "/api/wifi-adapters".into(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call_api(
        &member_guest_token,
        "GET",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // `machine_prefix` token cannot inspect or mutate non-matching `member-box`.
    let (s, _) = call_api(
        &prefix_token,
        "GET",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Viewer can read shared `member-box` Wi-Fi status, but cannot attach or detach (403).
    let (s, _) = call_api(
        &viewer_vm_token,
        "GET",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call_api(
        &viewer_vm_token,
        "PUT",
        format!("/api/machines/{member_vm_id}/wifi"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call_api(
        &viewer_vm_token,
        "DELETE",
        format!("/api/machines/{member_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Admin detaches cleanly so member can attach via `lab:vm`.
    let (s, _) = call_api(
        &admin_vm_token,
        "DELETE",
        format!("/api/machines/{admin_vm_id}/wifi"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, attached) = call_api(
        &member_vm_token,
        "PUT",
        format!("/api/machines/{member_vm_id}/wifi"),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{attached}");
    assert_eq!(attached["attached"], true);
}
