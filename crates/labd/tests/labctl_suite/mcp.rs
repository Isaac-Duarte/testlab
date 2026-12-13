//! End-to-end integration tests for `labctl mcp` over `tokio::io::duplex` against a real
//! in-process `labd` router backed by `FakeProvider`.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::Parser;
use lab_core::{Image, ImageKind, ImageState, MachineState, Resources};
use labctl::cli::{Cli, run};
use labctl::client::Client;
use labctl::mcp::{McpConfig, serve};
use labd::catalog::Catalog;
use labd::images::store::{self, ImageRecord};
use labd::images::{FakeImages, ImageLibrary, seed};
use labd::test_support::{TEST_USER_HEADER, TestApp, test_app, test_app_custom};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
use uuid::Uuid;

const ALICE: &str = "alice@example.com";

async fn serve_labd(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

async fn wrap_as_alice(app: TestApp) -> (TestApp, String) {
    let router = app.router.clone().layer(middleware::from_fn(
        |mut req: Request, next: Next| async move {
            req.headers_mut()
                .insert(TEST_USER_HEADER, HeaderValue::from_static(ALICE));
            next.run(req).await
        },
    ));
    let url = serve_labd(router).await;
    (app, url)
}

async fn labd_as_alice() -> (TestApp, String) {
    wrap_as_alice(test_app().await).await
}

async fn labd_with_library_as_alice() -> (TestApp, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let mut lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    lib.timeouts.poll = std::time::Duration::from_millis(20);
    lib.timeouts.heartbeat = std::time::Duration::from_millis(60);
    let app = test_app_custom(Arc::new(lib), move |c| {
        c.data_dir = data;
        c.ready_timeout_secs = 1;
    })
    .await;
    let golden_dir = dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let golden_path = golden_dir.join("win11-24h2.qcow2");
    std::fs::write(&golden_path, b"golden").unwrap();
    store::insert_image(
        &app.state.db,
        &ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "win11-24h2".into(),
                kind: ImageKind::Golden,
                name: "win11-24h2".into(),
                path: golden_path.to_string_lossy().into(),
                state: ImageState::Ready,
                size_bytes: Some(6),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: labd::db::now(),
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
    let (app, url) = wrap_as_alice(app).await;
    (app, url, dir)
}

/// In-process MCP test harness driving `labctl::mcp::serve` over `tokio::io::duplex`.
struct McpHarness {
    to_server: DuplexStream,
    from_server: BufReader<DuplexStream>,
    next_id: i64,
    server_task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl McpHarness {
    fn spawn(url: &str, prefix: Option<&str>) -> Self {
        let client = Client::new(url).unwrap();
        let config = McpConfig::new(prefix.map(str::to_owned)).unwrap();
        let (to_server, server_in) = tokio::io::duplex(256 * 1024);
        let (server_out, from_server) = tokio::io::duplex(256 * 1024);
        let server_task =
            tokio::spawn(serve(client, config, BufReader::new(server_in), server_out));
        Self {
            to_server,
            from_server: BufReader::new(from_server),
            next_id: 1,
            server_task,
        }
    }

    async fn send_raw(&mut self, line: &str) {
        self.to_server.write_all(line.as_bytes()).await.unwrap();
        self.to_server.write_all(b"\n").await.unwrap();
        self.to_server.flush().await.unwrap();
    }

    async fn recv_json(&mut self) -> Value {
        let mut line = String::new();
        let n = self.from_server.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF from MCP server");
        serde_json::from_str(&line).expect("server output must be valid JSON-RPC")
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send_raw(&msg.to_string()).await;
        let resp = self.recv_json().await;
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], id);
        resp
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send_raw(&msg.to_string()).await;
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error for {name}: {resp}"
        );
        resp["result"].clone()
    }

    async fn call_tool_json(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.call_tool(name, arguments).await;
        assert!(
            !result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            "tool {name} returned error: {result}"
        );
        let text = result["content"][0]["text"]
            .as_str()
            .expect("expected text content");
        serde_json::from_str(text).expect("expected JSON in tool text content")
    }

    async fn shutdown(self) {
        drop(self.to_server);
        drop(self.from_server);
        self.server_task.await.unwrap().unwrap();
    }
}

/// Configure `FakeProvider` to simulate a Windows software pack + runbook while leaving every
/// other guest command (sysprep, Linux generalize, `guest_exec`) to `FakeProvider`'s defaults.
fn install_fake_windows_pack_guest(app: &TestApp) {
    let installed = Arc::new(AtomicBool::new(false));
    let provider = app.provider.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_program, args| {
        let ok = |s: String| {
            Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: s,
                stderr: String::new(),
            })
        };
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("Get-ChildItem") && script.contains("ConvertTo-Json") {
            provider.guest_files.lock().unwrap().insert(
                r"C:\Windows\Temp\testlab-logs\pack-sample.log".to_owned(),
                b"2026-12-11 INFO sample pack connected to tenant\n".to_vec(),
            );
            return ok(
                r#"[{"staged":"C:\\Windows\\Temp\\testlab-logs\\pack-sample.log","source":"C:\\ProgramData\\SamplePack\\pack.log","size":48,"copied":48,"truncated":false,"error":null}]"#
                    .into(),
            );
        }
        // Only intercept GuestScriptRunner wrapper scripts (leave sysprep/uptime/guest_exec to FakeProvider).
        if !script.contains("testlab-run-") {
            return None;
        }
        if script.contains("icacls") || script.contains("Remove-Item") && !script.contains("try {")
        {
            return ok(String::new());
        }
        let pushed_script = {
            let latest = provider
                .pushes
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(_, p, _)| p.ends_with("script.ps1"))
                .map(|(_, p, _)| p.clone());
            latest
                .and_then(|p| provider.guest_files.lock().unwrap().get(&p).cloned())
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default()
        };
        if pushed_script.contains("HOOK=INSTALL") {
            installed.store(true, Ordering::SeqCst);
            return ok("installed ok\n".into());
        }
        if pushed_script.contains("HOOK=UNINSTALL") {
            installed.store(false, Ordering::SeqCst);
            return ok("uninstalled ok\n".into());
        }
        if pushed_script.contains("HOOK=CHECK") {
            if installed.load(Ordering::SeqCst) {
                return ok(
                    r#"{"state":"installed","healthy":true,"version":"2.18.1.411","summary":"Sample Pack running","checks":[{"name":"service","status":"ok","detail":"Running"}]}"#
                        .into(),
                );
            }
            return Some(lab_core::ExecOutput {
                exit_code: 3,
                stdout: r#"{"state":"not_installed","healthy":false,"summary":"Not installed"}"#
                    .into(),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("HOOK=ACTION") {
            return ok("action ok\n".into());
        }
        if pushed_script.contains("HOOK=RUNBOOK") {
            return ok("runbook ok\n".into());
        }
        // Let FakeProvider handle sysprep, uptime, hostname, and arbitrary guest_exec.
        None
    }));
}

#[tokio::test]
async fn handshake_protocol_negotiation_and_tool_schemas() {
    let (_app, url) = labd_as_alice().await;
    let mut mcp = McpHarness::spawn(&url, None);

    // Supported version is echoed verbatim.
    let init = mcp
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "labctl");

    // Notification MUST produce zero output; the very next response must be `ping`.
    mcp.notify("notifications/initialized", json!({})).await;
    let pong = mcp.request("ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));

    // Unsupported version falls back to 2025-03-26.
    let fallback = mcp
        .request("initialize", json!({ "protocolVersion": "1999-01-01" }))
        .await;
    assert_eq!(fallback["result"]["protocolVersion"], "2025-03-26");

    // Malformed JSON -> -32700 Parse error.
    mcp.send_raw("{not valid json").await;
    let parse_err = mcp.recv_json().await;
    assert_eq!(parse_err["error"]["code"], -32700);

    // Unknown method -> -32601 Method not found.
    let unknown_method = mcp.request("nonexistent/method", json!({})).await;
    assert_eq!(unknown_method["error"]["code"], -32601);

    // Unknown tool -> -32602 Invalid params.
    let unknown_tool = mcp
        .request(
            "tools/call",
            json!({ "name": "no_such_tool", "arguments": {} }),
        )
        .await;
    assert_eq!(unknown_tool["error"]["code"], -32602);

    // Every tool in tools/list has valid JSON Schema type:"object", declared required fields,
    // and explicit MCP 2025-06-18 annotations.
    let list = mcp.request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), lab_mcp::schema::tool_definitions().len());
    assert!(tools.iter().any(|t| t["name"] == "list_nodes"));
    assert!(tools.iter().any(|t| t["name"] == "rename_machine"));
    assert!(tools.iter().any(|t| t["name"] == "attach_media"));
    assert!(tools.iter().any(|t| t["name"] == "eject_media"));
    assert!(tools.iter().any(|t| t["name"] == "delete_image"));
    assert!(tools.iter().any(|t| t["name"] == "guest_act"));
    assert!(tools.iter().any(|t| t["name"] == "get_trajectory"));

    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
        assert!(
            tool["annotations"].is_object(),
            "{name} missing annotations"
        );
        assert!(
            tool["annotations"]["destructiveHint"].is_boolean(),
            "{name} missing destructiveHint"
        );
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object", "{name}: {schema}");
        let props = schema["properties"].as_object().unwrap();
        if let Some(req) = schema.get("required").and_then(Value::as_array) {
            for field in req {
                let key = field.as_str().unwrap();
                assert!(
                    props.contains_key(key),
                    "tool {name} requires undeclared property {key}"
                );
            }
        }
    }

    mcp.shutdown().await;
}

#[tokio::test]
async fn full_e2e_vm_guest_agent_snapshot_network_and_base_image_flow() {
    let has_xorriso = seed::xorriso_available();
    let (_lib_dir, app, url) = if has_xorriso {
        let (app, url, dir) = labd_with_library_as_alice().await;
        (Some(dir), app, url)
    } else {
        let (app, url) = labd_as_alice().await;
        (None, app, url)
    };
    install_fake_windows_pack_guest(&app);

    // Seed a software pack, profile, artifact, and runbook via labd's API.
    let client = Client::new(&url).unwrap();
    let pack = client
        .request(
            reqwest::Method::POST,
            "/api/packs",
            Some(json!({
                "manifest": {
                    "schema_version": 1,
                    "slug": "e2e-pack",
                    "name": "E2E Pack",
                    "params": [
                        { "key": "tenant", "label": "Tenant", "kind": "string", "required": true, "member_visible": true },
                        { "key": "code", "label": "Code", "kind": "secret", "required": true }
                    ],
                    "actions": [
                        {
                            "slug": "ping-svc",
                            "label": "Ping Service",
                            "os": { "windows": { "shell": "powershell", "script": "# HOOK=ACTION\nWrite-Host ok" } }
                        }
                    ],
                    "os": {
                        "windows": {
                            "mode": "automatic",
                            "shell": "powershell",
                            "artifact": { "default_source": "upload", "fallback_filename": "pack.msi", "magic_check": "msi" },
                            "install": { "script": "# HOOK=INSTALL\nexit 0" },
                            "health_check": { "script": "# HOOK=CHECK\nexit 0" },
                            "uninstall": { "script": "# HOOK=UNINSTALL\nexit 0" },
                            "logs": { "paths": [{ "root": "C:\\ProgramData\\SamplePack", "extensions": [".log"] }] }
                        }
                    }
                }
            })),
        )
        .await
        .unwrap();
    let pack_id = pack["id"].as_str().unwrap().to_owned();
    let msi_bytes = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1MSI".to_vec();
    let msi_sha = {
        use sha2::{Digest as _, Sha256};
        hex::encode(Sha256::digest(&msi_bytes))
    };
    let start = client
        .request(
            reqwest::Method::POST,
            "/api/packs/uploads",
            Some(json!({
                "purpose": "pack_artifact",
                "pack_id": pack_id,
                "os": "windows",
                "file_name": "pack.msi",
                "size_bytes": msi_bytes.len(),
                "sha256": msi_sha
            })),
        )
        .await
        .unwrap();
    let upload_id = start["upload_id"].as_str().unwrap();
    reqwest::Client::new()
        .patch(format!("{url}/api/packs/uploads/{upload_id}?offset=0"))
        .body(msi_bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    client
        .request(
            reqwest::Method::POST,
            &format!("/api/packs/uploads/{upload_id}/complete"),
            Some(json!({ "sha256": msi_sha })),
        )
        .await
        .unwrap();
    let profile = client
        .request(
            reqwest::Method::POST,
            "/api/pack-profiles",
            Some(json!({
                "pack_id": pack_id,
                "name": "E2E-Profile",
                "params": { "tenant": "e2e.example" },
                "secrets": { "code": "secret-code-123" }
            })),
        )
        .await
        .unwrap();
    let profile_id = profile["id"].as_str().unwrap().to_owned();
    client
        .request(
            reqwest::Method::POST,
            "/api/runbooks",
            Some(json!({
                "manifest": {
                    "schema_version": 1,
                    "slug": "e2e-runbook",
                    "name": "E2E Runbook",
                    "os": { "windows": { "shell": "powershell", "script": "# HOOK=RUNBOOK\nWrite-Host ok" } }
                }
            })),
        )
        .await
        .unwrap();

    let mut mcp = McpHarness::spawn(&url, None);

    // Discovery tools.
    let cap = mcp.call_tool_json("host_capacity", json!({})).await;
    assert!(cap["cpu_threads"].as_u64().unwrap() > 0);
    let cat = mcp.call_tool_json("list_catalog", json!({})).await;
    assert!(!cat["os"].as_array().unwrap().is_empty());
    let packs_res = mcp.call_tool_json("list_packs", json!({})).await;
    assert_eq!(packs_res["count"], 1);
    let profiles = mcp.call_tool_json("list_pack_profiles", json!({})).await;
    assert_eq!(profiles["count"], 1);
    let rbs = mcp.call_tool_json("list_runbooks", json!({})).await;
    assert_eq!(rbs["count"], 1);
    let net_opts = mcp.call_tool_json("get_network_options", json!({})).await;
    assert!(!net_opts["presets"].as_array().unwrap().is_empty());

    // create_machine (wait=true) -> Windows VM for full agent + guest + base image E2E.
    let created = mcp
        .call_tool_json(
            "create_machine",
            json!({
                "name": "win-e2e",
                "os_variant": "win11-24h2",
                "size": "small",
                "take_clean_snapshot": true,
                "wait": true
            }),
        )
        .await;
    assert_eq!(created["machine"]["name"], "win-e2e");
    assert_eq!(created["machine"]["state"], "running");
    assert_eq!(created["job"]["state"], "succeeded");
    let create_job_id = created["job"]["id"].as_str().unwrap().to_owned();

    // get_machine + get_job + get_job_logs + wait_for_job.
    let detail = mcp
        .call_tool_json("get_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(detail["machine"]["name"], "win-e2e");
    assert!(
        detail["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "clean")
    );
    assert!(!detail["recent_jobs"].as_array().unwrap().is_empty());

    let job_obj = mcp
        .call_tool_json("get_job", json!({ "job_id": create_job_id }))
        .await;
    assert_eq!(job_obj["state"], "succeeded");
    let _logs = mcp
        .call_tool_json(
            "get_job_logs",
            json!({ "job_id": create_job_id, "tail": 10 }),
        )
        .await;
    let waited = mcp
        .call_tool_json("wait_for_job", json!({ "job_id": create_job_id }))
        .await;
    assert_eq!(waited["job"]["state"], "succeeded");

    // guest_exec (shell defaults to true).
    let exec = mcp
        .call_tool_json(
            "guest_exec",
            json!({
                "machine": "win-e2e",
                "command": "Write-Output hello-from-mcp"
            }),
        )
        .await;
    assert_eq!(exec["exit_code"], 0);
    assert!(!exec["truncated"].as_bool().unwrap());

    // guest_push_file validation: reject neither or both.
    let neither = mcp
        .call_tool(
            "guest_push_file",
            json!({ "machine": "win-e2e", "path": "C:\\Temp\\bad.txt" }),
        )
        .await;
    assert_eq!(neither["isError"], true);
    let both = mcp
        .call_tool(
            "guest_push_file",
            json!({
                "machine": "win-e2e",
                "path": "C:\\Temp\\bad.txt",
                "content": "hi",
                "content_base64": "aGk="
            }),
        )
        .await;
    assert_eq!(both["isError"], true);

    // guest_push_file (UTF-8) -> guest_pull_file (UTF-8 & base64).
    let pushed = mcp
        .call_tool_json(
            "guest_push_file",
            json!({
                "machine": "win-e2e",
                "path": "C:\\Temp\\probe.txt",
                "content": "testlab-mcp-ok\n"
            }),
        )
        .await;
    assert_eq!(pushed["bytes_written"], 15);

    let pulled = mcp
        .call_tool_json(
            "guest_pull_file",
            json!({
                "machine": "win-e2e",
                "path": "C:\\Temp\\probe.txt"
            }),
        )
        .await;
    assert_eq!(pulled["encoding"], "utf-8");
    assert_eq!(pulled["content"], "testlab-mcp-ok\n");
    assert_eq!(pulled["truncated"], false);

    let pulled_b64 = mcp
        .call_tool_json(
            "guest_pull_file",
            json!({
                "machine": "win-e2e",
                "path": "C:\\Temp\\probe.txt",
                "as_text": false
            }),
        )
        .await;
    assert_eq!(pulled_b64["encoding"], "base64");
    assert_eq!(
        B64.decode(pulled_b64["content_base64"].as_str().unwrap())
            .unwrap(),
        b"testlab-mcp-ok\n"
    );

    // guest_screenshot -> MCP image content block with PNG magic header + text summary.
    let shot = mcp
        .call_tool("guest_screenshot", json!({ "machine": "win-e2e" }))
        .await;
    assert!(
        !shot
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    let blocks = shot["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["type"], "image");
    assert_eq!(blocks[0]["mimeType"], "image/png");
    let png_bytes = B64.decode(blocks[0]["data"].as_str().unwrap()).unwrap();
    assert!(
        png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "screenshot must decode to a valid PNG"
    );
    assert_eq!(blocks[1]["type"], "text");
    assert!(blocks[1]["text"].as_str().unwrap().contains("bytes"));

    // Software Pack + Runbook E2E: install -> check -> action -> logs -> runbook -> uninstall.
    let installed = mcp
        .call_tool_json(
            "install_pack",
            json!({ "machine": "win-e2e", "pack": "e2e-pack", "profile": profile_id }),
        )
        .await;
    assert_eq!(installed["job"]["state"], "succeeded");
    assert_eq!(installed["pack"]["version"], "2.18.1.411");

    let status = mcp
        .call_tool_json(
            "check_pack_health",
            json!({ "machine": "win-e2e", "pack": "e2e-pack" }),
        )
        .await;
    assert_eq!(status["job"]["state"], "succeeded");
    assert_eq!(status["pack"]["state"], "installed");

    let act_res = mcp
        .call_tool_json(
            "run_pack_action",
            json!({ "machine": "win-e2e", "pack": "e2e-pack", "action": "ping-svc" }),
        )
        .await;
    assert_eq!(act_res["job"]["state"], "succeeded");

    let collected = mcp
        .call_tool_json(
            "collect_pack_logs",
            json!({ "machine": "win-e2e", "pack": "e2e-pack" }),
        )
        .await;
    assert_eq!(collected["job"]["state"], "succeeded");
    let files = collected["archive"]["files"].as_array().unwrap();
    assert!(
        files
            .iter()
            .any(|f| f["path"] == "MANIFEST.txt" && f["text"].is_string()),
        "expected MANIFEST.txt extracted as readable text: {files:?}"
    );
    assert!(
        files.iter().any(|f| {
            f["text"]
                .as_str()
                .is_some_and(|c| c.contains("sample pack connected to tenant"))
        }),
        "expected staged pack log file extracted into readable text: {files:?}"
    );

    let rb_res = mcp
        .call_tool_json(
            "run_runbook",
            json!({ "machine": "win-e2e", "runbook": "e2e-runbook" }),
        )
        .await;
    assert_eq!(rb_res["job"]["state"], "succeeded");
    assert!(
        rb_res["result"]["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("runbook ok")
    );

    let uninstalled = mcp
        .call_tool_json(
            "uninstall_pack",
            json!({ "machine": "win-e2e", "pack": "e2e-pack" }),
        )
        .await;
    assert_eq!(uninstalled["job"]["state"], "succeeded");

    // make_base_image -> verify reusable image appears in list_images (requires ImageLibrary + xorriso).
    if has_xorriso {
        let base_img = mcp
            .call_tool_json(
                "make_base_image",
                json!({
                    "machine": "win-e2e",
                    "name": "Win11 E2E Base",
                    "description": "Created by MCP test"
                }),
            )
            .await;
        assert_eq!(base_img["job"]["state"], "succeeded");
        let imgs = mcp.call_tool_json("list_images", json!({})).await;
        assert!(
            imgs.as_array()
                .unwrap()
                .iter()
                .any(|i| i["id"] == base_img["image"]["id"] && i["state"] == "ready")
        );
    }

    // Network condition: offline -> isolated(group) -> normal, plus validation checks.
    let net_offline = mcp
        .call_tool_json(
            "set_network_condition",
            json!({ "machine": "win-e2e", "mode": "offline" }),
        )
        .await;
    assert_eq!(net_offline["network_condition"]["mode"], "offline");

    let net_iso = mcp
        .call_tool_json(
            "set_network_condition",
            json!({ "machine": "win-e2e", "mode": "isolated", "group": "lab1" }),
        )
        .await;
    assert_eq!(net_iso["network_condition"]["mode"], "isolated");
    assert_eq!(net_iso["network_condition"]["group"], "lab1");

    let bad_slow = mcp
        .call_tool(
            "set_network_condition",
            json!({ "machine": "win-e2e", "mode": "slow" }),
        )
        .await;
    assert_eq!(bad_slow["isError"], true);

    let net_normal = mcp
        .call_tool_json(
            "set_network_condition",
            json!({ "machine": "win-e2e", "mode": "normal" }),
        )
        .await;
    assert_eq!(net_normal["network_condition"]["mode"], "normal");

    // Snapshots: create -> revert (with keep_current_as) -> list -> delete.
    let snap = mcp
        .call_tool_json(
            "create_snapshot",
            json!({
                "machine": "win-e2e",
                "name": "checkpoint-1",
                "description": "before test"
            }),
        )
        .await;
    assert_eq!(snap["job"]["state"], "succeeded");

    let reverted = mcp
        .call_tool_json(
            "revert_snapshot",
            json!({
                "machine": "win-e2e",
                "snapshot": "checkpoint-1",
                "keep_current_as": "saved-before-revert"
            }),
        )
        .await;
    assert_eq!(reverted["job"]["state"], "succeeded");
    assert_eq!(reverted["saved_snapshot"]["name"], "saved-before-revert");

    let snaps = mcp
        .call_tool_json("list_snapshots", json!({ "machine": "win-e2e" }))
        .await;
    let snap_names: Vec<&str> = snaps["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(snap_names.contains(&"checkpoint-1"), "{snap_names:?}");
    assert!(
        snap_names.contains(&"saved-before-revert"),
        "{snap_names:?}"
    );

    let del_snap = mcp
        .call_tool_json(
            "delete_snapshot",
            json!({ "machine": "win-e2e", "snapshot": "saved-before-revert" }),
        )
        .await;
    assert_eq!(del_snap["job"]["state"], "succeeded");

    // Lifecycle: hibernate -> resume (start) -> hibernate -> discard (stop --force) -> start -> restart -> delete.
    let hibernated = mcp
        .call_tool_json("hibernate_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(hibernated["job"]["kind"], "hibernate");
    assert_eq!(hibernated["machine"]["state"], "hibernated");

    let resumed = mcp
        .call_tool_json("start_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(resumed["machine"]["state"], "running");

    let hibernated_again = mcp
        .call_tool_json("hibernate_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(hibernated_again["machine"]["state"], "hibernated");

    let stopped = mcp
        .call_tool_json(
            "stop_machine",
            json!({ "machine": "win-e2e", "force": true }),
        )
        .await;
    assert_eq!(stopped["machine"]["state"], "stopped");

    let started = mcp
        .call_tool_json("start_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(started["machine"]["state"], "running");

    let restarted = mcp
        .call_tool_json("restart_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(restarted["machine"]["state"], "running");

    let deleted = mcp
        .call_tool_json("delete_machine", json!({ "machine": "win-e2e" }))
        .await;
    assert_eq!(deleted["job"]["state"], "succeeded");

    mcp.shutdown().await;
}

#[tokio::test]
async fn prefix_isolation_and_imported_machine_refusal() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let (app, url) = wrap_as_alice(app).await;

    // Pre-create a personal (non-prefixed) VM directly via labd API.
    let client = Client::new(&url).unwrap();
    let personal = client
        .api()
        .create_machine(&lab_core::CreateMachineRequest {
            name: "personal-vm".into(),
            os: lab_core::OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            size: lab_core::SizePreset::Small,
            resources: None,
            packs: vec![],
            take_clean_snapshot: false,
            network: None,
            expires_in_days: None,
            base_image_id: None,
            iso_image_id: None,
            disk_bus: None,
            secure_boot: None,
            tpm: None,
            attach_virtio_win: None,
            network_condition: None,
            node_id: None,
            node_labels: Vec::new(),
            tags: Vec::new(),
            group_id: None,
            visibility: None,
        })
        .await
        .unwrap();
    client
        .wait_job(personal.job.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();

    // Adopt an imported VM whose name EVEN starts with `e2e-` to verify imported VMs are always refused.
    app.provider.add_existing(
        "e2e-imported",
        MachineState::Running,
        Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 24,
        },
    );
    let rec = labd::reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(rec.imported, 1);

    let mut mcp = McpHarness::spawn(&url, Some("e2e-"));

    // Non-prefixed create_machine is refused.
    let bad_create = mcp
        .call_tool(
            "create_machine",
            json!({
                "name": "other-vm",
                "os_variant": "ubuntu-24.04-server",
                "take_clean_snapshot": false
            }),
        )
        .await;
    assert_eq!(bad_create["isError"], true);
    assert!(
        bad_create["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("e2e-"),
        "{bad_create}"
    );

    // Prefixed create_machine succeeds.
    let ok_create = mcp
        .call_tool_json(
            "create_machine",
            json!({
                "name": "e2e-linux-1",
                "os_variant": "ubuntu-24.04-server",
                "take_clean_snapshot": false
            }),
        )
        .await;
    assert_eq!(ok_create["machine"]["name"], "e2e-linux-1");

    // list_machines scopes to --prefix by default (excluding personal-vm and e2e-imported).
    let scoped = mcp.call_tool_json("list_machines", json!({})).await;
    let names: Vec<&str> = scoped["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["e2e-linux-1"]);

    // Opting out of in_prefix_only shows all non-imported machines (imported machines are always excluded).
    let all = mcp
        .call_tool_json("list_machines", json!({ "in_prefix_only": false }))
        .await;
    assert_eq!(all["count"], 2);
    assert!(
        all["machines"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["name"] != "e2e-imported")
    );

    // Non-prefixed machine is refused on guest_exec, delete_machine, and get_machine
    // (both by existing name, by nonexistent non-prefixed name, and by UUID).
    let personal_uuid = personal.machine.id.to_string();
    for (tool, args) in [
        (
            "guest_exec",
            json!({ "machine": "personal-vm", "command": "id" }),
        ),
        ("delete_machine", json!({ "machine": "personal-vm" })),
        ("hibernate_machine", json!({ "machine": "personal-vm" })),
        (
            "resize_machine",
            json!({ "machine": "personal-vm", "vcpus": 4 }),
        ),
        ("get_machine", json!({ "machine": "personal-vm" })),
        ("get_machine", json!({ "machine": "prod-vm" })),
        ("get_machine", json!({ "machine": personal_uuid })),
    ] {
        let res = mcp.call_tool(tool, args).await;
        assert_eq!(res["isError"], true, "{tool} should refuse non-prefixed VM");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("outside the allowed --prefix 'e2e-'")
                && text.contains("'e2e-*' machines"),
            "{tool}: {text}"
        );
    }

    // A nonexistent UUID still reminds the caller that the server is scoped to `e2e-*`.
    let missing_uuid = mcp
        .call_tool(
            "get_machine",
            json!({ "machine": "00000000-0000-4000-8000-000000000000" }),
        )
        .await;
    assert_eq!(missing_uuid["isError"], true);
    let text = missing_uuid["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("--prefix 'e2e-'"), "{text}");

    // A nonexistent name within the prefix reports normal not-found with MCP list_machines hint.
    let missing_in_prefix = mcp
        .call_tool("get_machine", json!({ "machine": "e2e-does-not-exist" }))
        .await;
    assert_eq!(missing_in_prefix["isError"], true);
    let text = missing_in_prefix["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("no machine called 'e2e-does-not-exist'"),
        "{text}"
    );
    assert!(text.contains("list_machines"), "{text}");
    assert!(!text.contains("labctl"), "{text}");

    // Imported VM is refused even though its name matches `e2e-`!
    for (tool, args) in [
        (
            "guest_exec",
            json!({ "machine": "e2e-imported", "command": "id" }),
        ),
        ("delete_machine", json!({ "machine": "e2e-imported" })),
        ("hibernate_machine", json!({ "machine": "e2e-imported" })),
        (
            "resize_machine",
            json!({ "machine": "e2e-imported", "vcpus": 4 }),
        ),
        ("guest_screenshot", json!({ "machine": "e2e-imported" })),
    ] {
        let res = mcp.call_tool(tool, args).await;
        assert_eq!(res["isError"], true, "{tool} should refuse imported VM");
        assert!(
            res["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("imported"),
            "{tool}: {res}"
        );
    }

    // Prefixed machine works for guest_exec and delete_machine.
    let exec = mcp
        .call_tool_json(
            "guest_exec",
            json!({ "machine": "e2e-linux-1", "command": "uname -a" }),
        )
        .await;
    assert_eq!(exec["exit_code"], 0);

    // Async delete_machine followed by wait_for_job/get_job/get_job_logs must succeed under
    // --prefix even after the machine record has been deleted.
    let queued_del = mcp
        .call_tool_json(
            "delete_machine",
            json!({ "machine": "e2e-linux-1", "wait": false }),
        )
        .await;
    let del_job_id = queued_del["job"]["id"].as_str().unwrap().to_owned();
    let waited = mcp
        .call_tool_json("wait_for_job", json!({ "job_id": del_job_id }))
        .await;
    assert_eq!(waited["job"]["state"], "succeeded");
    assert_eq!(waited["job"]["machine_name"], "e2e-linux-1");
    assert_eq!(waited["job"]["machine_imported"], false);

    // Calling wait_for_job, get_job, and get_job_logs again after deletion is already complete
    // exercises the deleted-machine metadata fallback directly.
    let waited_after = mcp
        .call_tool_json("wait_for_job", json!({ "job_id": del_job_id }))
        .await;
    assert_eq!(waited_after["job"]["state"], "succeeded");
    let got_after = mcp
        .call_tool_json("get_job", json!({ "job_id": del_job_id }))
        .await;
    assert_eq!(got_after["state"], "succeeded");
    assert_eq!(got_after["machine_name"], "e2e-linux-1");
    let logs_after = mcp
        .call_tool_json("get_job_logs", json!({ "job_id": del_job_id }))
        .await;
    assert_eq!(logs_after["job_id"], del_job_id);

    mcp.shutdown().await;
}

#[tokio::test]
async fn cli_rejects_empty_prefix() {
    let cli = Cli::try_parse_from(["labctl", "mcp", "--prefix", "   "]).unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(cli, &mut out, &mut err).await;
    assert_eq!(code, 1);
    assert!(out.is_empty(), "nothing may be written to stdout");
    let stderr = String::from_utf8(err).unwrap();
    assert!(stderr.contains("--prefix must not be empty"), "{stderr}");
}

#[tokio::test]
async fn create_machine_omitted_size_defaults_to_smallest_fitting_preset() {
    let (_app, url) = labd_as_alice().await;
    let mut mcp = McpHarness::spawn(&url, None);

    // Omitting `size` for Ubuntu Desktop auto-selects `medium` (4 vCPU, 4096 MiB, 40 GiB).
    let created = mcp
        .call_tool_json(
            "create_machine",
            json!({
                "name": "desk-mcp",
                "os_variant": "ubuntu-24.04-desktop",
                "take_clean_snapshot": false,
                "wait": true
            }),
        )
        .await;
    assert_eq!(created["job"]["state"], "succeeded");
    assert_eq!(created["machine"]["resources"]["vcpus"], 4);
    assert_eq!(created["machine"]["resources"]["memory_mib"], 4096);
    assert_eq!(created["machine"]["resources"]["disk_gib"], 40);

    // Explicit `size: "small"` is still honored and rejected by labd's minimum check.
    let err = mcp
        .call_tool(
            "create_machine",
            json!({
                "name": "desk-mcp-small",
                "os_variant": "ubuntu-24.04-desktop",
                "size": "small",
                "take_clean_snapshot": false
            }),
        )
        .await;
    assert_eq!(err["isError"], true, "{err}");
    assert!(
        err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needs at least"),
        "{err}"
    );

    mcp.shutdown().await;
}

#[tokio::test]
async fn mcp_list_nodes_and_node_id_filter_and_unknown_field_rejection() {
    let (_app, url) = labd_as_alice().await;
    let mut mcp = McpHarness::spawn(&url, None);

    let nodes = mcp.call_tool_json("list_nodes", json!({})).await;
    assert_eq!(nodes["count"], 1);
    let arr = nodes["nodes"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "local");
    assert_eq!(arr[0]["status"], "online");

    // Unknown argument is rejected by `deny_unknown_fields`.
    let bad = mcp
        .call_tool("list_nodes", json!({ "unexpected": true }))
        .await;
    assert_eq!(bad["isError"], true, "{bad}");

    // create_machine with explicit node_id + list_machines filtered by node_id.
    let created = mcp
        .call_tool_json(
            "create_machine",
            json!({
                "name": "mcp-node-box",
                "os_variant": "ubuntu-24.04-server",
                "node_id": "local",
                "take_clean_snapshot": false,
                "wait": true
            }),
        )
        .await;
    assert_eq!(created["machine"]["node_id"], "local");

    let filtered = mcp
        .call_tool_json("list_machines", json!({ "node_id": "local" }))
        .await;
    let filtered_arr = filtered["machines"].as_array().unwrap();
    assert_eq!(filtered_arr.len(), 1);
    assert_eq!(filtered_arr[0]["name"], "mcp-node-box");

    let empty = mcp
        .call_tool_json("list_machines", json!({ "node_id": "other-node" }))
        .await;
    assert!(empty["machines"].as_array().unwrap().is_empty());

    mcp.shutdown().await;
}
