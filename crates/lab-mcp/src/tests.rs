//! Unit tests for MCP protocol annotations, profiles, structuredContent, CUA tools, and error recovery.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{ApiError, Machine, McpProfile, TokenScope};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{ClientError, ClientResult};
use crate::protocol::{CallToolResult, ContentBlock, JsonRpcRequest};
use crate::transport::{ApiTransport, BinaryResponse, HttpMethod};
use crate::{McpConfig, handle_request};

struct RecordedCall {
    method: HttpMethod,
    path: String,
    body: Option<Value>,
}

type JsonResponder =
    Box<dyn Fn(HttpMethod, &str, Option<&Value>) -> ClientResult<Value> + Send + Sync>;
type BinaryResponder = Box<dyn Fn(&str) -> ClientResult<BinaryResponse> + Send + Sync>;

struct MockTransport {
    calls: Mutex<Vec<RecordedCall>>,
    json_handler: JsonResponder,
    binary_handler: BinaryResponder,
}

impl MockTransport {
    fn new(json_handler: JsonResponder, binary_handler: BinaryResponder) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            json_handler,
            binary_handler,
        }
    }

    fn json<F>(handler: F) -> Self
    where
        F: Fn(HttpMethod, &str, Option<&Value>) -> ClientResult<Value> + Send + Sync + 'static,
    {
        Self::new(Box::new(handler), Box::new(|_| unreachable!()))
    }

    fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn last_body(&self, method: HttpMethod, path_suffix: &str) -> Value {
        self.take_calls()
            .into_iter()
            .rev()
            .find(|c| c.method == method && c.path.ends_with(path_suffix))
            .and_then(|c| c.body)
            .expect("expected matching recorded call with body")
    }
}

#[async_trait]
impl ApiTransport for MockTransport {
    async fn request_json(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<Value>,
        _timeout: Option<Duration>,
    ) -> ClientResult<Value> {
        self.calls.lock().unwrap().push(RecordedCall {
            method,
            path: path.to_owned(),
            body: body.clone(),
        });
        (self.json_handler)(method, path, body.as_ref())
    }

    async fn get_bytes(&self, path: &str, _timeout: Option<Duration>) -> ClientResult<Vec<u8>> {
        self.get_bytes_with_headers(path, None)
            .await
            .map(|r| r.bytes)
    }

    async fn get_bytes_with_headers(
        &self,
        path: &str,
        _timeout: Option<Duration>,
    ) -> ClientResult<BinaryResponse> {
        self.calls.lock().unwrap().push(RecordedCall {
            method: HttpMethod::Get,
            path: path.to_owned(),
            body: None,
        });
        (self.binary_handler)(path)
    }
}

fn noop_transport() -> MockTransport {
    MockTransport::new(
        Box::new(|_, _, _| Ok(Value::Null)),
        Box::new(|_| {
            Ok(BinaryResponse {
                bytes: Vec::new(),
                headers: BTreeMap::new(),
            })
        }),
    )
}

fn sample_machine(id: Uuid, name: &str) -> Machine {
    serde_json::from_value(json!({
        "id": id, "name": name, "owner_id": Uuid::nil(), "owner_login": "alice@example.com",
        "os": "linux", "os_variant": "ubuntu-24.04-desktop", "provider": "libvirt",
        "node_id": "local", "node_name": "local", "backend_ref": format!("tl-{name}"),
        "state": "running", "resources": { "vcpus": 4, "memory_mib": 4096, "disk_gib": 40 },
        "ip_address": "192.168.122.10", "notes": "", "shared": false, "imported": false,
        "created_at": "2026-01-01T00:00:00Z", "state_changed_at": "2026-01-01T00:00:00Z",
        "expires_at": null
    }))
    .unwrap()
}

fn sample_imported(id: Uuid, name: &str) -> Machine {
    let mut m = sample_machine(id, name);
    m.imported = true;
    m
}

fn sample_job(id: Uuid, kind: &str, state: &str, machine_id: Option<Uuid>) -> Value {
    json!({
        "id": id, "kind": kind, "state": state, "machine_id": machine_id,
        "user_id": Uuid::nil(), "message": state, "progress": 1.0,
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    })
}

fn sample_recording(id: Uuid, mid: Uuid, name: &str) -> Value {
    json!({
        "id": id, "machine_id": mid, "machine_name": name, "started_by": "alice@example.com",
        "started_at": "2026-01-01T00:00:00Z", "ended_at": null, "duration_secs": null,
        "size_bytes": 64, "protocol": "vnc", "capped": false
    })
}

fn sample_image(id: Uuid, catalog_id: &str, kind: &str, name: &str) -> Value {
    json!({
        "id": id, "catalog_id": catalog_id, "kind": kind, "name": name,
        "path": format!("/var/lib/testlab/images/{name}"), "state": "ready",
        "size_bytes": 1024, "sha256": null, "managed": true, "used_by": 0,
        "used_by_names": [], "job_id": null, "error": null,
        "created_at": "2026-01-01T00:00:00Z", "baked_packs": []
    })
}

fn sample_custom_image(id: Uuid, catalog_id: &str, name: &str, disk_gib: u64) -> Value {
    let mut img = sample_image(id, catalog_id, "golden", name);
    img["custom"] = json!({
        "description": "", "os": "linux", "created_by": Uuid::nil(),
        "created_by_login": "alice@example.com", "source_machine_id": Uuid::nil(),
        "source_machine_name": "src", "disk_gib": disk_gib
    });
    img
}

fn sample_custom_iso(id: Uuid, name: &str) -> Value {
    let mut img = sample_image(id, "custom", "iso", name);
    img["custom_iso"] = json!({
        "description": "", "os": "linux", "created_by": Uuid::nil(),
        "created_by_login": "alice@example.com"
    });
    img
}

fn sample_catalog() -> Value {
    json!({
        "os": [{
            "id": "ubuntu-24.04-server", "os": "linux", "name": "Ubuntu 24.04 Server",
            "description": "", "available": true, "minutes": 2,
            "min": { "vcpus": 1, "memory_mib": 1024, "disk_gib": 16 }
        }],
        "presets": [
            { "id": "small", "os": "linux", "vcpus": 2, "memory_mib": 2048, "disk_gib": 24 },
            { "id": "medium", "os": "linux", "vcpus": 4, "memory_mib": 4096, "disk_gib": 40 },
            { "id": "large", "os": "linux", "vcpus": 8, "memory_mib": 16384, "disk_gib": 80 }
        ],
        "media": []
    })
}

fn api_err(status: u16, code: &str, msg: &str) -> ClientError {
    ClientError::Api {
        status,
        error: ApiError {
            code: code.into(),
            message: msg.into(),
            hint: None,
            field: None,
        },
    }
}

fn text_of(res: &CallToolResult) -> &str {
    match &res.content[0] {
        ContentBlock::Text { text } => text,
        other @ ContentBlock::Image { .. } => panic!("expected text block, got {other:?}"),
    }
}

fn json_of(res: &CallToolResult) -> Value {
    serde_json::from_str(text_of(res)).expect("expected JSON text block")
}

async fn rpc(transport: &MockTransport, config: &McpConfig, method: &str, params: Value) -> Value {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: method.into(),
        params: Some(params),
    };
    handle_request(transport, config, req)
        .await
        .unwrap()
        .result
        .expect("expected JSON-RPC result")
}

async fn call_tool(
    transport: &MockTransport,
    config: &McpConfig,
    name: &str,
    arguments: Value,
) -> CallToolResult {
    let val = rpc(
        transport,
        config,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await;
    serde_json::from_value(val).unwrap()
}

#[tokio::test]
async fn initialize_returns_cua_guidance_and_profile_filtering_works() {
    let transport = noop_transport();
    let full_cfg = McpConfig::default();
    let init = rpc(
        &transport,
        &full_cfg,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    let instructions = init["instructions"].as_str().unwrap();
    for needle in [
        "guest_exec",
        "guest_ui_tree",
        "guest_act",
        "guest_type_secret",
        "guest_request_human",
    ] {
        assert!(instructions.contains(needle), "missing {needle}");
    }

    let full_arr = rpc(&transport, &full_cfg, "tools/list", json!({}))
        .await
        .get("tools")
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(full_arr.len(), 77);

    let mouse_def = full_arr
        .iter()
        .find(|t| t["name"] == "guest_mouse")
        .unwrap();
    assert_eq!(
        mouse_def["annotations"],
        json!({ "title": "Send Guest Mouse Input", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false })
    );
    let del_def = full_arr
        .iter()
        .find(|t| t["name"] == "delete_machine")
        .unwrap();
    assert_eq!(del_def["annotations"]["destructiveHint"], true);

    let cua_cfg = McpConfig::default().with_profile(McpProfile::Cua);
    let cua_init = rpc(&transport, &cua_cfg, "initialize", json!({})).await;
    assert!(
        cua_init["instructions"]
            .as_str()
            .unwrap()
            .contains("Active profile: 'cua'")
    );
    let cua_tools = rpc(&transport, &cua_cfg, "tools/list", json!({})).await;
    let cua_arr = cua_tools["tools"].as_array().unwrap();
    assert_eq!(cua_arr.len(), 20);
    assert!(cua_arr.iter().any(|t| t["name"] == "guest_act"));
    assert!(!cua_arr.iter().any(|t| t["name"] == "install_pack"));

    let infra_cfg = McpConfig::default().with_profile(McpProfile::Infra);
    let infra_tools = rpc(&transport, &infra_cfg, "tools/list", json!({})).await;
    let infra_arr = infra_tools["tools"].as_array().unwrap();
    for name in [
        "create_machine",
        "attach_media",
        "eject_media",
        "list_nodes",
    ] {
        assert!(infra_arr.iter().any(|t| t["name"] == name));
    }
    assert!(!infra_arr.iter().any(|t| t["name"] == "guest_act"));
}

#[tokio::test]
async fn guest_screenshot_parses_headers_into_structured_content_and_passes_query_params() {
    let machine = sample_machine(Uuid::new_v4(), "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |_, path, _| {
            if path.starts_with("/api/machines") {
                return Ok(json!([machine]));
            }
            Ok(Value::Null)
        }),
        Box::new(|_| {
            let headers = BTreeMap::from([
                ("content-type".into(), "image/webp".into()),
                ("x-image-width".into(), "1280".into()),
                ("x-image-height".into(), "800".into()),
                ("x-full-width".into(), "2560".into()),
                ("x-full-height".into(), "1600".into()),
                ("x-logical-width".into(), "1280".into()),
                ("x-logical-height".into(), "800".into()),
                ("x-scale-factor".into(), "2.0".into()),
                ("x-crop-x".into(), "100".into()),
                ("x-crop-y".into(), "50".into()),
            ]);
            Ok(BinaryResponse {
                bytes: b"RIFF\x00\x00\x00\x00WEBPVP8L".to_vec(),
                headers,
            })
        }),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_screenshot",
        json!({
            "machine": "cua-vm", "grid": true,
            "region": { "x": 100, "y": 50, "width": 640, "height": 400 },
            "max_long_edge": 1280, "format": "webp"
        }),
    )
    .await;

    assert!(!res.is_error, "{res:?}");
    assert_eq!(res.content.len(), 2);
    assert!(
        matches!(&res.content[0], ContentBlock::Image { mime_type, .. } if mime_type == "image/webp")
    );
    assert_eq!(
        res.structured_content.unwrap(),
        json!({
            "width": 1280, "height": 800, "full_width": 2560, "full_height": 1600,
            "logical_width": 1280, "logical_height": 800, "scale_factor": 2.0,
            "crop_x": 100, "crop_y": 50, "format": "webp"
        })
    );
    let shot_path = transport
        .take_calls()
        .into_iter()
        .find(|c| c.path.contains("/screenshot"))
        .unwrap()
        .path;
    for q in [
        "grid=true",
        "x=100&y=50&w=640&h=400",
        "max_long_edge=1280",
        "format=webp",
    ] {
        assert!(shot_path.contains(q), "{shot_path}");
    }
}

#[tokio::test]
async fn guest_ui_tree_defaults_to_yaml_with_structured_content() {
    let machine = sample_machine(Uuid::new_v4(), "cua-vm");
    let transport = MockTransport::json(move |method, path, body| {
        if method == HttpMethod::Get && path.starts_with("/api/machines") {
            return Ok(json!([machine]));
        }
        if method == HttpMethod::Post && path.ends_with("/ui-tree") {
            assert_eq!(body.unwrap()["format"], "yaml");
            return Ok(json!({
                "epoch": 7,
                "yaml": "window: \"Settings\" [active]\n  - e1 Button \"Apply\" (500, 320)\n",
                "windows": [{ "title": "Settings", "x": 0, "y": 0, "width": 1280, "height": 800, "center_x": 640, "center_y": 400, "active": true }],
                "elements": [{ "ref_id": "e1", "name": "Apply", "control_type": "Button", "x": 460, "y": 305, "width": 80, "height": 30, "center_x": 500, "center_y": 320, "enabled": true, "focused": false }],
                "truncated": false
            }));
        }
        Ok(Value::Null)
    });

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_ui_tree",
        json!({ "machine": "cua-vm" }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert!(text_of(&res).contains("e1 Button \"Apply\""));
    let sc = res.structured_content.unwrap();
    assert_eq!(sc["epoch"], 7);
    assert_eq!(sc["truncated"], false);
    assert_eq!(sc["elements"][0]["ref_id"], "e1");
    assert_eq!(sc["windows"][0]["title"], "Settings");
}

#[tokio::test]
async fn guest_act_returns_image_block_and_structured_content_without_base64_bloat() {
    let machine = sample_machine(Uuid::new_v4(), "cua-vm");
    let transport = MockTransport::json(move |method, path, body| {
        if method == HttpMethod::Get && path.starts_with("/api/machines") {
            return Ok(json!([machine]));
        }
        if method == HttpMethod::Post && path.ends_with("/act") {
            let req = body.unwrap();
            assert_eq!(req["steps"].as_array().unwrap().len(), 2);
            assert_eq!(req["include_screenshot"], true);
            return Ok(json!({
                "steps_executed": 2, "failed_step": null, "error": null,
                "settle": { "settled": true, "changed_ratio": 0.04, "elapsed_ms": 420 },
                "screenshot_base64": "AQID",
                "screenshot_meta": {
                    "width": 1280, "height": 800, "full_width": 1280, "full_height": 800,
                    "logical_width": 1280, "logical_height": 800, "scale_factor": 1.0,
                    "crop_x": 0, "crop_y": 0, "format": "webp"
                }
            }));
        }
        Ok(Value::Null)
    });

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [
                { "action": "click", "target_ref": "e1", "epoch": 7 },
                { "action": "type", "text": "hello", "unicode_mode": "auto" }
            ],
            "settle": { "timeout_ms": 2000 },
            "include_screenshot": true, "format": "webp", "intent": "fill search box"
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert_eq!(res.content.len(), 2);
    assert!(
        matches!(&res.content[0], ContentBlock::Image { data, mime_type } if data == "AQID" && mime_type == "image/webp")
    );
    let sc = res.structured_content.unwrap();
    assert_eq!(sc["steps_executed"], 2);
    assert!(sc["failed_step"].is_null());
    assert_eq!(sc["settle"]["settled"], true);
    assert_eq!(sc["screenshot_meta"]["width"], 1280);
    assert!(sc.get("screenshot_base64").is_none());
}

#[tokio::test]
async fn new_cua_tools_dispatch_to_pinned_rest_routes_with_structured_outputs() {
    let (mid, approval_id, rec_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::json(move |method, path, body| {
        if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
            return Ok(json!([machine]));
        }
        let mp = |suffix: &str| format!("/api/machines/{mid}/{suffix}");
        match (method, path) {
            (HttpMethod::Post, p) if p == mp("focus-window") => {
                assert_eq!(body.unwrap()["title"], "Firefox");
                Ok(json!({ "focused": true, "title": "Firefox" }))
            }
            (HttpMethod::Post, p) if p == mp("release-inputs") => {
                assert!(body.is_none());
                Ok(Value::Null)
            }
            (HttpMethod::Post, p) if p == mp("wait-for") => {
                assert_eq!(body.unwrap()["condition"]["kind"], "port");
                Ok(json!({ "matched": true, "elapsed_ms": 350, "detail": "port 8080 open" }))
            }
            (HttpMethod::Post, p) if p == mp("type-secret") => {
                assert_eq!(body.unwrap()["secret_ref"], "pack:app/password");
                assert_eq!(body.unwrap()["submit_enter"], true);
                Ok(json!({ "typed": true }))
            }
            (HttpMethod::Post, p) if p == mp("hitl/request") => Ok(json!({
                "id": approval_id, "machine_id": mid, "status": "pending", "reason": "2FA code",
                "console_url": format!("/machines/{mid}"), "created_at": "2026-01-01T00:00:00Z",
                "resolved_at": null, "resolved_by": null
            })),
            (HttpMethod::Get, p) if p == mp(&format!("hitl/{approval_id}")) => Ok(json!({
                "id": approval_id, "machine_id": mid, "status": "approved", "reason": "2FA code",
                "console_url": format!("/machines/{mid}"), "created_at": "2026-01-01T00:00:00Z",
                "resolved_at": "2026-01-01T00:01:00Z", "resolved_by": "alice@example.com"
            })),
            (HttpMethod::Post, p) if p == mp("recordings/headless/start") => {
                assert_eq!(body, Some(&json!({})));
                Ok(json!({ "recording_id": rec_id }))
            }
            (HttpMethod::Post, p) if p == mp("recordings/headless/stop") => {
                assert_eq!(body, Some(&json!({})));
                Ok(json!({ "stopped": true }))
            }
            (HttpMethod::Get, p) if p == mp("recordings") => {
                Ok(json!([sample_recording(rec_id, mid, "cua-vm")]))
            }
            (HttpMethod::Get, p) if p == format!("/api/recordings/{rec_id}/trajectory") => {
                Ok(json!([{
                    "seq": 1, "ts_ms": 1_733_961_600_000_i64, "actor": "lab_1234",
                    "tool": "guest_act", "intent": "click submit", "args_redacted": { "steps": 1 }, "settled": true
                }]))
            }
            (HttpMethod::Post, p) if p == mp("keys") => {
                assert_eq!(
                    body.unwrap()["action"],
                    json!({ "hold": { "hold_ms": 250 } })
                );
                assert_eq!(body.unwrap()["unicode_mode"], "clipboard");
                Ok(json!({ "events_sent": 1 }))
            }
            (HttpMethod::Post, p) if p == mp("mouse") => {
                let req = body.unwrap();
                assert_eq!(req["action"], "triple_click");
                assert_eq!(req["target_ref"], "e5");
                assert_eq!(req["epoch"], 3);
                assert_eq!(req["modifiers"], json!(["Shift"]));
                Ok(
                    json!({ "action": "triple_click", "x": 300, "y": 200, "screen_width": 1280, "screen_height": 800 }),
                )
            }
            _ => panic!("unexpected request: {method:?} {path} body={body:?}"),
        }
    });

    let cfg = McpConfig::default();
    let ro = McpConfig::default().with_allowed_scopes(vec![TokenScope::Read]);
    for (tool, use_cfg, args, key, expected) in [
        (
            "guest_focus_window",
            &cfg,
            json!({ "machine": "cua-vm", "title": "Firefox" }),
            Some("focused"),
            json!(true),
        ),
        (
            "guest_release_inputs",
            &cfg,
            json!({ "machine": "cua-vm" }),
            Some("released"),
            json!(true),
        ),
        (
            "guest_wait_for",
            &cfg,
            json!({ "machine": "cua-vm", "condition": { "kind": "port", "port": 8080 }, "timeout_ms": 5000 }),
            Some("matched"),
            json!(true),
        ),
        (
            "guest_type_secret",
            &cfg,
            json!({ "machine": "cua-vm", "secret_ref": "pack:app/password", "submit_enter": true }),
            None,
            Value::Null,
        ),
        (
            "guest_request_human",
            &cfg,
            json!({ "machine": "cua-vm", "reason": "2FA code" }),
            Some("status"),
            json!("pending"),
        ),
        (
            "guest_check_human",
            &cfg,
            json!({ "machine": "cua-vm", "approval_id": approval_id.to_string() }),
            Some("status"),
            json!("approved"),
        ),
        (
            "guest_recording_start",
            &cfg,
            json!({ "machine": "cua-vm" }),
            Some("recording_id"),
            json!(rec_id.to_string()),
        ),
        (
            "guest_recording_stop",
            &cfg,
            json!({ "machine": "cua-vm" }),
            Some("stopped"),
            json!(true),
        ),
        (
            "get_trajectory",
            &ro,
            json!({ "recording_id": rec_id.to_string() }),
            Some("count"),
            json!(1),
        ),
        (
            "guest_send_keys",
            &cfg,
            json!({ "machine": "cua-vm", "keys": ["Space"], "action": "hold", "hold_ms": 250, "unicode_mode": "clipboard" }),
            None,
            Value::Null,
        ),
        (
            "guest_mouse",
            &cfg,
            json!({ "machine": "cua-vm", "action": "triple_click", "target_ref": "e5", "epoch": 3, "modifiers": ["Shift"] }),
            None,
            Value::Null,
        ),
    ] {
        let res = call_tool(&transport, use_cfg, tool, args).await;
        assert!(!res.is_error, "{tool}: {res:?}");
        if let Some(k) = key {
            assert_eq!(res.structured_content.unwrap()[k], expected, "{tool}");
        }
    }
}

#[test]
fn recoverable_cua_errors_produce_actionable_structured_is_error_results() {
    for (status, code, expected_tool) in [
        (409, "stale_ref", "guest_ui_tree"),
        (409, "hitl_paused", "guest_check_human"),
        (409, "vm_locked", "guest_unlock"),
        (409, "settle_timeout", "guest_screenshot"),
        (409, "window_not_found", "guest_ui_tree"),
        (429, "rate_limited", "guest_act"),
    ] {
        let res = CallToolResult::from_client_error(&api_err(
            status,
            code,
            &format!("failed with {code}"),
        ));
        assert!(res.is_error);
        let sc = res.structured_content.as_ref().unwrap();
        assert_eq!(sc["code"], code);
        assert_eq!(sc["status"], status);
        assert_eq!(sc["recoverable"], true);
        assert_eq!(sc["suggested_tool"], expected_tool);
        assert!(sc["hint"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(text_of(&res).contains("Recovery:") && text_of(&res).contains(expected_tool));
    }
}

#[tokio::test]
async fn clone_machine_forwards_warm_checkpoint_and_from_snapshot() {
    let (mid, cloned_id, job_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (machine, cloned) = (
        sample_machine(mid, "src-vm"),
        sample_machine(cloned_id, "fork-vm"),
    );
    let transport = MockTransport::json(move |method, path, body| {
        if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
            return Ok(json!([machine]));
        }
        if method == HttpMethod::Post && path == format!("/api/machines/{mid}/clone") {
            let req = body.unwrap();
            assert_eq!(req["name"], "fork-vm");
            assert_eq!(req["warm_checkpoint"], true);
            assert_eq!(req["from_snapshot"], "logged-in");
            return Ok(
                json!({ "machine": cloned, "job": sample_job(job_id, "clone", "queued", Some(cloned_id)) }),
            );
        }
        panic!("unexpected request: {method:?} {path}");
    });

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "clone_machine",
        json!({ "machine": "src-vm", "name": "fork-vm", "from_snapshot": "logged-in", "warm_checkpoint": true, "wait": false }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
}

#[tokio::test]
async fn guest_act_marks_failed_step_as_is_error_while_returning_fail_fast_screenshot() {
    let machine = sample_machine(Uuid::new_v4(), "cua-vm");
    let transport = MockTransport::json(move |method, path, _| {
        if method == HttpMethod::Get && path.starts_with("/api/machines") {
            return Ok(json!([machine]));
        }
        if method == HttpMethod::Post && path.ends_with("/act") {
            return Ok(json!({
                "steps_executed": 1, "failed_step": 1,
                "error": "stale_ref: element e9 no longer exists",
                "screenshot_base64": "AQID",
                "screenshot_meta": {
                    "width": 1280, "height": 800, "full_width": 1280, "full_height": 800,
                    "logical_width": 1280, "logical_height": 800, "scale_factor": 1.0,
                    "crop_x": 0, "crop_y": 0, "format": "png"
                }
            }));
        }
        Ok(Value::Null)
    });

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [{ "action": "click", "x": 10, "y": 20 }, { "action": "click", "target_ref": "e9", "epoch": 1 }],
            "include_screenshot": true
        }),
    )
    .await;
    assert!(res.is_error);
    assert!(
        matches!(&res.content[0], ContentBlock::Image { mime_type, .. } if mime_type == "image/png")
    );
    let sc = res.structured_content.unwrap();
    assert_eq!(sc["steps_executed"], 1);
    assert_eq!(sc["failed_step"], 1);
}

#[tokio::test]
async fn job_tools_enforce_prefix_and_non_imported_isolation() {
    let (ok_mid, foreign_mid, imported_mid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (ok_m, foreign_m, imp_m) = (
        sample_machine(ok_mid, "e2e-web"),
        sample_machine(foreign_mid, "prod-db"),
        sample_imported(imported_mid, "e2e-imported"),
    );
    let (ok_j, foreign_j, imp_j, orphan_j) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p == format!("/api/machines/{ok_mid}") => Ok(json!(ok_m)),
        (HttpMethod::Get, p) if p == format!("/api/machines/{foreign_mid}") => Ok(json!(foreign_m)),
        (HttpMethod::Get, p) if p == format!("/api/machines/{imported_mid}") => Ok(json!(imp_m)),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{ok_j}") => {
            Ok(sample_job(ok_j, "start_machine", "succeeded", Some(ok_mid)))
        }
        (HttpMethod::Get, p) if p == format!("/api/jobs/{foreign_j}") => Ok(sample_job(
            foreign_j,
            "start_machine",
            "succeeded",
            Some(foreign_mid),
        )),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{imp_j}") => Ok(sample_job(
            imp_j,
            "start_machine",
            "succeeded",
            Some(imported_mid),
        )),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{orphan_j}") => {
            Ok(sample_job(orphan_j, "start_machine", "succeeded", None))
        }
        (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{ok_j}/log")) => Ok(json!([])),
        (HttpMethod::Post, p) if p == format!("/api/jobs/{ok_j}/cancel") => {
            Ok(sample_job(ok_j, "start_machine", "succeeded", Some(ok_mid)))
        }
        _ => panic!("disallowed or unexpected API call: {method:?} {path}"),
    });

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    let unprefixed = McpConfig::default();
    for tool in ["get_job", "get_job_logs", "wait_for_job", "cancel_job"] {
        for (cfg, jid, expect_err) in [
            (&prefixed, foreign_j, true),
            (&prefixed, orphan_j, true),
            (&unprefixed, imp_j, true),
            (&prefixed, ok_j, false),
        ] {
            let r = call_tool(&transport, cfg, tool, json!({ "job_id": jid.to_string() })).await;
            assert_eq!(r.is_error, expect_err, "{tool} jid={jid}: {r:?}");
        }
    }
}

#[tokio::test]
async fn get_trajectory_by_recording_id_enforces_prefix_and_non_imported_isolation() {
    let (ok_mid, foreign_mid, imported_mid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let machines = vec![
        sample_machine(ok_mid, "e2e-web"),
        sample_machine(foreign_mid, "prod-db"),
        sample_imported(imported_mid, "e2e-imported"),
    ];
    let (ok_rec, foreign_rec, imported_rec) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?all=true") => Ok(json!(machines)),
        (HttpMethod::Get, p) if p == format!("/api/machines/{ok_mid}/recordings") => {
            Ok(json!([sample_recording(ok_rec, ok_mid, "e2e-web")]))
        }
        (HttpMethod::Get, p) if p == format!("/api/recordings/{ok_rec}/trajectory") => Ok(json!([{
            "seq": 1, "ts_ms": 1_733_961_600_000_i64, "actor": "lab_1234",
            "tool": "guest_act", "intent": "ok", "args_redacted": {}, "settled": true
        }])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{foreign_mid}/recordings") => Ok(
            json!([sample_recording(foreign_rec, foreign_mid, "prod-db")]),
        ),
        _ => panic!("disallowed or unexpected API call: {method:?} {path}"),
    });

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    let unprefixed = McpConfig::default();
    assert!(
        call_tool(
            &transport,
            &prefixed,
            "get_trajectory",
            json!({ "recording_id": foreign_rec.to_string() })
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &unprefixed,
            "get_trajectory",
            json!({ "recording_id": imported_rec.to_string() })
        )
        .await
        .is_error
    );
    let r = call_tool(
        &transport,
        &prefixed,
        "get_trajectory",
        json!({ "recording_id": ok_rec.to_string() }),
    )
    .await;
    assert!(!r.is_error, "{r:?}");
    assert_eq!(r.structured_content.unwrap()["count"], 1);
}

#[tokio::test]
async fn jsonrpc_distinguishes_parse_error_invalid_request_null_id_and_oversized_frames() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    async fn send_recv(
        w: &mut tokio::io::DuplexStream,
        r: &mut BufReader<tokio::io::DuplexStream>,
        payload: &str,
    ) -> Value {
        w.write_all(payload.as_bytes()).await.unwrap();
        w.write_all(b"\n").await.unwrap();
        w.flush().await.unwrap();
        let mut line = String::new();
        assert!(r.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    let transport = noop_transport();
    let (mut cw, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        crate::serve_with_max_line_bytes(
            &transport,
            McpConfig::default(),
            BufReader::new(server_r),
            server_w,
            256,
        )
        .await
    });
    let mut reader = BufReader::new(client_r);

    let huge = format!(
        r#"{{"jsonrpc":"2.0","id":9,"method":"{}"}}"#,
        "x".repeat(600)
    );
    for (frame, code, id) in [
        ("{not-valid-json", crate::protocol::PARSE_ERROR, Value::Null),
        ("[]", crate::protocol::INVALID_REQUEST, Value::Null),
        (
            r#"{"jsonrpc":"2.0","id":7}"#,
            crate::protocol::INVALID_REQUEST,
            json!(7),
        ),
        (
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
            crate::protocol::INVALID_REQUEST,
            Value::Null,
        ),
        (huge.as_str(), crate::protocol::INVALID_REQUEST, Value::Null),
    ] {
        let resp = send_recv(&mut cw, &mut reader, frame).await;
        assert_eq!(resp["error"]["code"], code, "{frame}");
        assert_eq!(resp["id"], id, "{frame}");
    }

    cw.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    let resp = send_recv(
        &mut cw,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#,
    )
    .await;
    assert_eq!(resp["id"], 10);
    assert_eq!(resp["result"], json!({}));

    drop((cw, reader));
    task.await.unwrap().unwrap();
}

#[test]
fn extract_logs_zip_skips_binaries_without_consuming_text_budget() {
    use std::io::Write as _;

    let mut raw = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut raw));
        let opts = zip::write::SimpleFileOptions::default();
        let bin_blob = vec![0u8; 64 * 1024];
        for i in 0..5 {
            w.start_file(format!("dump-{i}.bin"), opts).unwrap();
            w.write_all(&bin_blob).unwrap();
        }
        w.start_file("app.log", opts).unwrap();
        w.write_all(b"INFO service healthy\n").unwrap();
        w.finish().unwrap();
    }

    let extracted = crate::tools::extract_logs_zip(&raw).unwrap();
    assert!(!extracted.truncated);
    assert_eq!(
        extracted.total_extracted_bytes,
        "INFO service healthy\n".len()
    );
    let log = extracted
        .files
        .iter()
        .find(|f| f.path == "app.log")
        .unwrap();
    assert_eq!(log.text.as_deref(), Some("INFO service healthy\n"));
    assert!(log.note.is_none());
}

#[test]
fn resolve_pack_profile_rejects_cross_pack_name_collision_and_empty_query() {
    let make_profile = |id: Uuid, pack_slug: &str, name: &str| -> lab_core::PackProfile {
        serde_json::from_value(json!({
            "id": id, "pack_id": Uuid::new_v4(), "pack_slug": pack_slug, "name": name,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    };
    let (p1, p2) = (
        make_profile(Uuid::new_v4(), "pack-a", "default"),
        make_profile(Uuid::new_v4(), "pack-b", "default"),
    );
    let p2_id = p2.id;
    let profiles = vec![p1, p2];

    assert!(crate::helpers::resolve_pack_profile(&profiles[..1], Some("")).is_err());
    assert!(crate::helpers::resolve_pack_profile(&profiles[..1], Some("   ")).is_err());
    assert!(
        crate::helpers::resolve_pack_profile(&profiles, Some("default"))
            .unwrap_err()
            .message()
            .contains("more than one")
    );
    assert_eq!(
        crate::helpers::resolve_pack_profile(&profiles, Some(&p2_id.to_string()))
            .unwrap()
            .id,
        p2_id
    );
}

#[tokio::test]
async fn guest_exec_and_guest_act_enforce_timeout_validation_and_max_sync_wait_cap() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::json(move |method, path, body| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines") => Ok(json!([machine])),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/exec") => {
            assert_eq!(body.unwrap()["timeout_secs"], 45);
            Ok(json!({ "exit_code": 0, "stdout": "ok\n", "stderr": "", "truncated": false }))
        }
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/act") => {
            assert_eq!(body.unwrap()["settle"]["timeout_ms"], 5000);
            Ok(json!({ "steps_executed": 1, "failed_step": null, "error": null }))
        }
        _ => panic!("unexpected request: {method:?} {path}"),
    });

    let capped = McpConfig::default().with_max_sync_wait_secs(45);
    assert!(
        call_tool(
            &transport,
            &capped,
            "guest_exec",
            json!({ "machine": "cua-vm", "command": "true", "timeout_secs": 0 })
        )
        .await
        .is_error
    );
    assert!(
        !call_tool(
            &transport,
            &capped,
            "guest_exec",
            json!({ "machine": "cua-vm", "command": "true", "timeout_secs": 300 })
        )
        .await
        .is_error
    );
    assert!(!call_tool(&transport, &capped, "guest_act", json!({ "machine": "cua-vm", "steps": [{ "action": "sleep", "ms": 40_000 }], "settle": { "timeout_ms": 60_000 } })).await.is_error);
}

#[tokio::test]
async fn list_machines_never_returns_imported() {
    let all = vec![
        sample_machine(Uuid::new_v4(), "e2e-web"),
        sample_machine(Uuid::new_v4(), "prod-db"),
        sample_imported(Uuid::new_v4(), "e2e-imp"),
        sample_imported(Uuid::new_v4(), "prod-imp"),
    ];
    let transport = MockTransport::json(move |method, path, _| {
        assert!(method == HttpMethod::Get && path.starts_with("/api/machines"));
        Ok(json!(all))
    });

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    for (cfg, args, expected_names) in [
        (McpConfig::default(), json!({}), vec!["e2e-web", "prod-db"]),
        (
            prefixed.clone(),
            json!({ "in_prefix_only": false }),
            vec!["e2e-web", "prod-db"],
        ),
        (prefixed, json!({}), vec!["e2e-web"]),
    ] {
        let r = call_tool(&transport, &cfg, "list_machines", args).await;
        assert!(!r.is_error);
        let parsed = json_of(&r);
        let names: Vec<&str> = parsed["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, expected_names);
    }
}

#[tokio::test]
async fn resolve_target_machine_enforces_prefix_before_imported_closes_oracle_and_prevents_hex_shadowing()
 {
    let in_prefix_id: Uuid = "cafe1234-0000-4000-8000-000000000001".parse().unwrap();
    let out_imported_id: Uuid = "deadbeef-0000-4000-8000-000000000002".parse().unwrap();
    let out_hex_name_id: Uuid = "99999999-0000-4000-8000-000000000003".parse().unwrap();
    let in_imported_id: Uuid = "aaaa1111-0000-4000-8000-000000000004".parse().unwrap();
    let missing_id: Uuid = "bbbb2222-0000-4000-8000-000000000005".parse().unwrap();

    let in_prefix = sample_machine(in_prefix_id, "e2e-web");
    let out_imported = sample_imported(out_imported_id, "secret-corp-vm");
    let out_hex_name = sample_machine(out_hex_name_id, "cafe");
    let in_imported = sample_imported(in_imported_id, "e2e-legacy");
    let all = vec![
        in_prefix.clone(),
        out_imported.clone(),
        out_hex_name,
        in_imported.clone(),
    ];

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?all=true") => Ok(json!(all)),
        (HttpMethod::Get, p) if p == format!("/api/machines/{out_imported_id}") => {
            Ok(json!(out_imported))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{in_imported_id}") => {
            Ok(json!(in_imported))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{missing_id}") => {
            Err(api_err(404, "not_found", "machine not found"))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{in_prefix_id}") => {
            Ok(json!(in_prefix))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{in_prefix_id}/snapshots") => {
            Ok(json!([]))
        }
        (HttpMethod::Get, p) if p == format!("/api/jobs?machine_id={in_prefix_id}") => {
            Ok(json!([]))
        }
        _ => panic!("unexpected request: {method:?} {path}"),
    });

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();

    let out_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": out_imported_id.to_string() }),
    )
    .await;
    assert!(out_res.is_error);
    let out_text = text_of(&out_res);
    assert!(!out_text.contains("secret-corp-vm") && !out_text.contains("imported"));

    let missing_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": missing_id.to_string() }),
    )
    .await;
    assert!(missing_res.is_error);
    assert_eq!(
        out_text.replace(&out_imported_id.to_string(), "<ID>"),
        text_of(&missing_res).replace(&missing_id.to_string(), "<ID>")
    );

    let shadow_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": "cafe" }),
    )
    .await;
    assert!(!shadow_res.is_error, "{shadow_res:?}");
    assert!(text_of(&shadow_res).contains("e2e-web"));

    let in_imp = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": in_imported_id.to_string() }),
    )
    .await;
    assert!(in_imp.is_error);
    assert!(
        text_of(&in_imp).contains("imported machine") && !text_of(&in_imp).contains("labctl mcp")
    );
}

#[tokio::test]
async fn list_packs_and_runbooks_accept_mac_os_filter() {
    let transport = MockTransport::json(|method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/packs" | "/api/runbooks") => Ok(json!([])),
        _ => panic!("unexpected call: {method:?} {path}"),
    });
    let cfg = McpConfig::default();
    assert!(
        !call_tool(&transport, &cfg, "list_packs", json!({ "os": "mac_os" }))
            .await
            .is_error
    );
    assert!(
        !call_tool(&transport, &cfg, "list_runbooks", json!({ "os": "mac_os" }))
            .await
            .is_error
    );
}

#[tokio::test]
async fn cua_recovery_preserves_specific_codes_from_conflict_capacity_and_guest_act_fail_fast() {
    for (code, msg, expected_code, expected_tool) in [
        (
            "conflict",
            "stale_ref: UI tree epoch 1 is stale",
            "stale_ref",
            "guest_ui_tree",
        ),
        (
            "conflict",
            "window_not_found: no visible desktop window matched",
            "window_not_found",
            "guest_ui_tree",
        ),
        (
            "conflict",
            "hitl_paused: machine is paused pending human approval",
            "hitl_paused",
            "guest_check_human",
        ),
        (
            "conflict",
            "vm_locked: desktop is locked",
            "vm_locked",
            "guest_unlock",
        ),
        (
            "conflict",
            "settle_timeout: framebuffer did not settle",
            "settle_timeout",
            "guest_screenshot",
        ),
        ("capacity", "not enough RAM", "capacity", "host_capacity"),
    ] {
        let res = CallToolResult::from_client_error(&api_err(409, code, msg));
        assert!(res.is_error);
        let sc = res.structured_content.unwrap();
        assert_eq!(sc["code"], expected_code);
        assert_eq!(sc["recoverable"], true);
        assert_eq!(sc["suggested_tool"], expected_tool);
    }

    let machine = sample_machine(Uuid::new_v4(), "cua-vm");
    let transport = MockTransport::json(move |method, path, _| {
        if method == HttpMethod::Get && path.starts_with("/api/machines") {
            return Ok(json!([machine]));
        }
        if method == HttpMethod::Post && path.ends_with("/act") {
            return Ok(
                json!({ "steps_executed": 1, "failed_step": 1, "error": "stale_ref: element e9 no longer exists" }),
            );
        }
        panic!("unexpected call: {method:?} {path}");
    });
    let act_res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_act",
        json!({ "machine": "cua-vm", "steps": [{ "action": "click", "target_ref": "e9", "epoch": 1 }] }),
    )
    .await;
    assert!(act_res.is_error);
    let sc = act_res.structured_content.unwrap();
    assert_eq!(sc["code"], "stale_ref");
    assert_eq!(sc["recoverable"], true);
    assert_eq!(sc["suggested_tool"], "guest_ui_tree");
    assert!(sc["recovery"].as_str().unwrap().contains("guest_ui_tree"));
}

#[tokio::test]
async fn get_trajectory_forwards_and_validates_limit() {
    let (mid, rec_id) = (Uuid::new_v4(), Uuid::new_v4());
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?all=true") => Ok(json!([machine])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}/recordings") => {
            Ok(json!([sample_recording(rec_id, mid, "cua-vm")]))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}/trajectory?limit=25") => {
            Ok(json!([]))
        }
        (HttpMethod::Get, p) if p == format!("/api/recordings/{rec_id}/trajectory?limit=50") => {
            Ok(json!([]))
        }
        _ => panic!("unexpected call: {method:?} {path}"),
    });
    let cfg = McpConfig::default();
    assert!(
        call_tool(
            &transport,
            &cfg,
            "get_trajectory",
            json!({ "machine": "cua-vm", "limit": 0 })
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &cfg,
            "get_trajectory",
            json!({ "machine": "cua-vm", "limit": 2001 })
        )
        .await
        .is_error
    );
    assert!(
        !call_tool(
            &transport,
            &cfg,
            "get_trajectory",
            json!({ "machine": "cua-vm", "limit": 25 })
        )
        .await
        .is_error
    );
    assert!(
        !call_tool(
            &transport,
            &cfg,
            "get_trajectory",
            json!({ "recording_id": rec_id.to_string(), "limit": 50 })
        )
        .await
        .is_error
    );
}

#[tokio::test]
async fn check_pack_health_cached_propagates_api_error() {
    let (mid, pack_id) = (Uuid::new_v4(), Uuid::new_v4());
    let machine = sample_machine(mid, "e2e-web");
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?all=true") => Ok(json!([machine])),
        (HttpMethod::Get, "/api/packs") => Ok(json!([{
            "id": pack_id, "slug": "demo-pack", "name": "Demo Pack", "description": "",
            "supported_os": ["linux"], "source": "builtin", "profile_count": 0,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}/packs") => {
            Err(api_err(500, "internal", "database unavailable"))
        }
        _ => panic!("unexpected call: {method:?} {path}"),
    });

    assert!(
        call_tool(
            &transport,
            &McpConfig::default(),
            "check_pack_health",
            json!({ "machine": "e2e-web", "pack": "demo-pack", "cached": true })
        )
        .await
        .is_error
    );
}

#[tokio::test]
async fn create_machines_poll_error_preserves_created_machine_and_job_ids() {
    let (m1_id, m2_id, j1_id, j2_id) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let (m1, m2) = (
        sample_machine(m1_id, "batch-1"),
        sample_machine(m2_id, "batch-2"),
    );
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/catalog") => Ok(sample_catalog()),
        (HttpMethod::Post, "/api/machines/batch") => Ok(json!({
            "machines": [
                { "machine": m1, "job": sample_job(j1_id, "create_machine", "queued", Some(m1_id)) },
                { "machine": m2, "job": sample_job(j2_id, "create_machine", "queued", Some(m2_id)) }
            ]
        })),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{j1_id}") => Ok(sample_job(
            j1_id,
            "create_machine",
            "succeeded",
            Some(m1_id),
        )),
        (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{j1_id}/log")) => Ok(json!([])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{m1_id}") => Ok(json!(m1)),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{j2_id}") => {
            Err(ClientError::local("simulated poll timeout", None))
        }
        _ => panic!("unexpected call: {method:?} {path}"),
    });

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "create_machines",
        json!({ "name": "batch", "count": 2, "os_variant": "ubuntu-24.04-server", "wait": true }),
    )
    .await;
    assert!(res.is_error);
    let payload = json_of(&res);
    assert_eq!(payload["machines"][0]["machine"]["id"], m1_id.to_string());
    assert_eq!(payload["pending"][0]["machine"]["id"], m2_id.to_string());
    assert_eq!(payload["pending"][0]["job"]["id"], j2_id.to_string());
}

#[tokio::test]
async fn guest_act_and_wait_for_reject_unknown_nested_fields() {
    let transport = noop_transport();
    let cfg = McpConfig::default();
    for (tool, args) in [
        (
            "guest_act",
            json!({ "machine": "cua-vm", "steps": [{ "action": "scroll", "scroll_delta": -5, "x": 100, "y": 200 }] }),
        ),
        (
            "guest_act",
            json!({ "machine": "cua-vm", "steps": [{ "action": "sleep", "ms": 50 }], "settle": { "unknown_field": 123 } }),
        ),
        (
            "guest_wait_for",
            json!({ "machine": "cua-vm", "condition": { "kind": "ui_element", "title": "Save" } }),
        ),
        (
            "guest_wait_for",
            json!({ "machine": "cua-vm", "condition": { "kind": "ui_element" } }),
        ),
        (
            "guest_wait_for",
            json!({ "machine": "cua-vm", "condition": { "kind": "screen_settle", "settle": { "bogus": true } } }),
        ),
    ] {
        assert!(
            call_tool(&transport, &cfg, tool, args).await.is_error,
            "{tool}"
        );
    }
}

#[tokio::test]
async fn stdio_serve_survives_invalid_utf8_validates_id_and_params_and_emits_progress() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    async fn read_json(r: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        assert!(r.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }

    let (mid, jid) = (Uuid::new_v4(), Uuid::new_v4());
    let machine = sample_machine(mid, "e2e-web");
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}") => Ok(json!(machine)),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{jid}") => {
            Ok(sample_job(jid, "start_machine", "succeeded", Some(mid)))
        }
        (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{jid}/log")) => Ok(json!([])),
        _ => panic!("unexpected call: {method:?} {path}"),
    });

    let (mut cw, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        crate::serve(
            &transport,
            McpConfig::default(),
            BufReader::new(server_r),
            server_w,
        )
        .await
    });
    let mut reader = BufReader::new(client_r);

    for (raw, code, expected_id) in [
        (
            &[0xff, 0xfe, b'\n'][..],
            crate::protocol::PARSE_ERROR,
            Value::Null,
        ),
        (
            b"{\"jsonrpc\":\"1.0\",\"method\":\"ping\"}\n",
            crate::protocol::INVALID_REQUEST,
            Value::Null,
        ),
        (
            b"{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}\n",
            crate::protocol::INVALID_REQUEST,
            Value::Null,
        ),
        (
            b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\",\"params\":123}\n",
            crate::protocol::INVALID_REQUEST,
            json!(42),
        ),
    ] {
        cw.write_all(raw).await.unwrap();
        cw.flush().await.unwrap();
        let resp = read_json(&mut reader).await;
        assert_eq!(resp["error"]["code"], code);
        assert_eq!(resp["id"], expected_id);
    }

    let call_frame = json!({
        "jsonrpc": "2.0", "id": 99, "method": "tools/call",
        "params": { "name": "wait_for_job", "arguments": { "job_id": jid.to_string() }, "_meta": { "progressToken": "tok-1" } }
    });
    cw.write_all(format!("{call_frame}\n").as_bytes())
        .await
        .unwrap();
    cw.flush().await.unwrap();

    let mut saw_progress = false;
    loop {
        let msg = read_json(&mut reader).await;
        if msg.get("method").and_then(Value::as_str) == Some("notifications/progress") {
            assert_eq!(msg["params"]["progressToken"], "tok-1");
            saw_progress = true;
        } else {
            assert_eq!(msg["id"], 99);
            assert!(msg["result"].is_object());
            break;
        }
    }
    assert!(saw_progress);
    drop((cw, reader));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn every_defined_tool_is_wired_in_dispatch() {
    let transport = noop_transport();
    let client = crate::transport::ApiClient::new(&transport);
    let cfg = McpConfig::default();
    for def in crate::schema::tool_definitions() {
        let outcome = crate::tools::dispatch(
            &client,
            &cfg,
            def.name,
            json!({ "__definitely_unknown_field__": 1 }),
            None,
        )
        .await;
        assert!(
            matches!(outcome, crate::tools::DispatchOutcome::Result(_)),
            "tool '{}'",
            def.name
        );
    }
}

#[tokio::test]
async fn rename_machine_sends_patch_and_enforces_prefix_and_validation() {
    let mid = Uuid::new_v4();
    let transport = MockTransport::json(move |method, path, body| match (method, path) {
        (HttpMethod::Get, "/api/machines" | "/api/machines?all=true") => {
            Ok(json!([sample_machine(mid, "ai-old-vm")]))
        }
        (HttpMethod::Patch, p) if p == format!("/api/machines/{mid}") => {
            let new_name = body.and_then(|b| b["name"].as_str()).unwrap_or("ai-old-vm");
            Ok(json!(sample_machine(mid, new_name)))
        }
        _ => Err(ClientError::local(
            format!("unexpected call: {method:?} {path}"),
            None,
        )),
    });
    let cfg = McpConfig::new(Some("ai-".into())).unwrap();

    for args in [
        json!({ "machine": "ai-old-vm", "name": "   " }),
        json!({ "machine": "ai-old-vm", "name": "prod-vm" }),
        json!({ "machine": "prod-vm", "name": "ai-new-vm" }),
    ] {
        assert!(
            call_tool(&transport, &cfg, "rename_machine", args)
                .await
                .is_error
        );
        assert!(transport.take_calls().is_empty());
    }

    let res = call_tool(
        &transport,
        &cfg,
        "rename_machine",
        json!({ "machine": "ai-old-vm", "name": "  ai-new-vm  " }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        transport.last_body(HttpMethod::Patch, &format!("/api/machines/{mid}")),
        json!({ "name": "ai-new-vm" })
    );
    assert_eq!(json_of(&res)["name"], "ai-new-vm");
}

#[tokio::test]
async fn delete_image_enforces_custom_only_and_prefix_and_sends_delete() {
    let (cat_id, other_id, pref_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let images_json = json!([
        sample_image(
            cat_id,
            "ubuntu-24.04-server",
            "golden",
            "Ubuntu 24.04 Server"
        ),
        sample_custom_image(other_id, "ubuntu-24.04-server", "shared-base", 24),
        sample_custom_image(pref_id, "ubuntu-24.04-server", "ai-custom-base", 24),
    ]);
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
        (HttpMethod::Delete, p) if p.starts_with("/api/images/") => Ok(Value::Null),
        _ => Err(ClientError::local(
            format!("unexpected call: {method:?} {path}"),
            None,
        )),
    });
    let cfg = McpConfig::new(Some("ai-".into())).unwrap();

    for img in ["  ", "Ubuntu 24.04 Server", "shared-base"] {
        assert!(
            call_tool(&transport, &cfg, "delete_image", json!({ "image": img }))
                .await
                .is_error
        );
        assert!(
            !transport
                .take_calls()
                .iter()
                .any(|c| c.method == HttpMethod::Delete)
        );
    }

    let res = call_tool(
        &transport,
        &cfg,
        "delete_image",
        json!({ "image": "ai-custom-base" }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert!(
        transport
            .take_calls()
            .iter()
            .any(|c| c.method == HttpMethod::Delete && c.path == format!("/api/images/{pref_id}"))
    );
    let parsed = json_of(&res);
    assert_eq!(
        parsed,
        json!({ "deleted": true, "id": pref_id, "name": "ai-custom-base" })
    );
}

#[tokio::test]
async fn create_machine_iso_boot_and_hardware_payload() {
    let (iso_id, golden_id, machine_id, job_id) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut golden = sample_custom_image(golden_id, "custom", "Debian 13", 40);
    golden["custom"]["boot_mode"] = json!("raw");
    let images_json = json!([sample_custom_iso(iso_id, "Debian 13"), golden]);
    let created = sample_machine(machine_id, "deb-install");

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
        (HttpMethod::Get, "/api/catalog") => Ok(sample_catalog()),
        (HttpMethod::Post, "/api/machines") => Ok(
            json!({ "machine": created, "job": sample_job(job_id, "create_machine", "queued", Some(machine_id)) }),
        ),
        _ => Err(ClientError::local(
            format!("unexpected call: {method:?} {path}"),
            None,
        )),
    });
    let cfg = McpConfig::default();

    let res = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({ "name": "deb-install", "iso_image_id": "Debian 13", "disk_bus": "sata", "secure_boot": true, "tpm": true, "attach_virtio_win": false, "wait": false }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let body = transport.last_body(HttpMethod::Post, "/api/machines");
    assert_eq!(body["os"], "linux");
    assert_eq!(body["os_variant"], "custom-iso");
    assert_eq!(body["iso_image_id"], iso_id.to_string());
    assert!(body.get("base_image_id").is_none() || body["base_image_id"].is_null());
    assert_eq!(body["disk_bus"], "sata");
    assert_eq!(body["secure_boot"], true);
    assert_eq!(body["tpm"], true);
    assert_eq!(body["attach_virtio_win"], false);

    let res = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({ "name": "deb-clone", "base_image_id": "Debian 13", "wait": false }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let body = transport.last_body(HttpMethod::Post, "/api/machines");
    assert_eq!(body["os"], "linux");
    assert_eq!(body["os_variant"], "custom");
    assert_eq!(body["base_image_id"], golden_id.to_string());
    assert_eq!(body["size"], "medium");

    assert!(call_tool(&transport, &cfg, "create_machine", json!({ "name": "bad-both", "base_image_id": "Debian 13", "iso_image_id": "Debian 13", "wait": false })).await.is_error);
    assert!(call_tool(&transport, &cfg, "create_machine", json!({ "name": "bad-packs", "iso_image_id": "Debian 13", "packs": [{ "pack": "demo" }], "wait": false })).await.is_error);
}

#[tokio::test]
async fn make_base_image_forwards_mode_field() {
    let (mid, img_id, jid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let machine = sample_machine(mid, "iso-vm");
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines") => Ok(json!([machine])),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/make-image") => Ok(json!({
            "image": sample_image(img_id, "custom", "golden", "Saved Raw"),
            "job": sample_job(jid, "make_image", "queued", Some(mid))
        })),
        _ => Err(ClientError::local(
            format!("unexpected call: {method:?} {path}"),
            None,
        )),
    });
    let cfg = McpConfig::default();

    for (args, expected_mode) in [
        (
            json!({ "machine": "iso-vm", "name": "Saved Raw", "mode": "raw", "wait": false }),
            "raw",
        ),
        (
            json!({ "machine": "iso-vm", "name": "Saved Auto", "wait": false }),
            "auto",
        ),
    ] {
        assert!(
            !call_tool(&transport, &cfg, "make_base_image", args)
                .await
                .is_error
        );
        assert_eq!(
            transport.last_body(HttpMethod::Post, "/make-image")["mode"],
            expected_mode
        );
    }
}

#[tokio::test]
async fn attach_media_and_eject_media_dispatch_and_validate() {
    let (mid, iso_id, golden_id, jid) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let machine = sample_machine(mid, "ai-vm");
    let mut attached = machine.clone();
    attached.attached_media = vec![lab_core::AttachedMedia {
        target_dev: "sda".into(),
        image_id: Some(iso_id),
        image_name: Some("Alpine 3.21".into()),
        boot_order: Some(1),
    }];
    let images_json = json!([
        sample_custom_iso(iso_id, "Alpine 3.21"),
        sample_image(golden_id, "ubuntu-24.04-server", "golden", "Ubuntu Base"),
    ]);

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?") => Ok(json!([machine])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}") => Ok(json!(attached)),
        (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/media") => {
            Ok(sample_job(jid, "update_media", "queued", Some(mid)))
        }
        (HttpMethod::Get, p) if p == format!("/api/jobs/{jid}") => {
            Ok(sample_job(jid, "update_media", "succeeded", Some(mid)))
        }
        (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{jid}/log")) => Ok(json!([])),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/media/eject") => {
            Ok(json!(machine))
        }
        _ => Err(ClientError::local(
            format!("unexpected call: {method:?} {path}"),
            None,
        )),
    });

    let cfg = McpConfig::new(Some("ai-".into())).unwrap();
    let ro_cfg = cfg.clone().with_allowed_scopes(vec![TokenScope::Read]);
    assert!(
        call_tool(
            &transport,
            &ro_cfg,
            "attach_media",
            json!({ "machine": "ai-vm", "image": "Alpine 3.21" })
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &ro_cfg,
            "eject_media",
            json!({ "machine": "ai-vm" })
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &cfg,
            "attach_media",
            json!({ "machine": "ai-vm", "image": "Ubuntu Base" })
        )
        .await
        .is_error
    );

    let res = call_tool(
        &transport,
        &cfg,
        "attach_media",
        json!({ "machine": "ai-vm", "image": "Alpine 3.21", "target_dev": "sda", "wait": true }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let attach_req = transport.last_body(HttpMethod::Post, "/media");
    assert_eq!(attach_req["image_id"], iso_id.to_string());
    assert_eq!(attach_req["target_dev"], "sda");
    let parsed = json_of(&res);
    assert_eq!(parsed["job"]["kind"], "update_media");
    assert_eq!(parsed["job"]["state"], "succeeded");
    assert_eq!(parsed["machine"]["attached_media"][0]["target_dev"], "sda");

    let res = call_tool(
        &transport,
        &cfg,
        "eject_media",
        json!({ "machine": "ai-vm", "target_dev": "sda" }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        transport.last_body(HttpMethod::Post, "/media/eject")["target_dev"],
        "sda"
    );
    assert_eq!(json_of(&res)["id"], mid.to_string());
}

#[tokio::test]
async fn metrics_and_move_machine_enforce_scopes_prefix_and_job_polling() {
    let (mid, other_mid, move_job_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (m_in, m_out) = (
        sample_machine(mid, "ai-vm"),
        sample_machine(other_mid, "prod-vm"),
    );
    let mut moved = sample_machine(mid, "ai-vm");
    moved.node_id = "kvm-2".into();
    moved.node_name = "KVM 2".into();

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, p) if p.starts_with("/api/machines?") => Ok(json!([m_in, m_out])),
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}") => Ok(json!(moved)),
        (HttpMethod::Get, "/api/nodes/kvm-1/metrics?limit=60") => Ok(json!({
            "node_id": "kvm-1",
            "points": [{ "ts": "2026-01-01T00:00:00Z", "cpu_usage_pct": 24.5, "load_avg_1m": 1.2, "memory_used_mib": 8192, "memory_total_mib": 32768, "disk_used_gib": 120, "disk_total_gib": 500, "running_vms": 2, "ws_rtt_ms": 4 }]
        })),
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}/metrics?limit=30") => Ok(json!({
            "machine_id": mid,
            "points": [{ "ts": "2026-01-01T00:00:00Z", "cpu_pct": 12.5, "memory_used_mib": 1024, "memory_total_mib": 4096, "disk_used_bytes": 5_368_709_120_u64 }]
        })),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/move") => Ok(sample_job(
            move_job_id,
            "restore_machine",
            "succeeded",
            Some(mid),
        )),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{move_job_id}") => Ok(sample_job(
            move_job_id,
            "restore_machine",
            "succeeded",
            Some(mid),
        )),
        (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{move_job_id}/log")) => {
            Ok(json!([{ "at": "2026-01-01T00:00:05Z", "message": "Restored on kvm-2" }]))
        }
        _ => panic!("unexpected call: {method:?} {path}"),
    });

    let ro_cfg = McpConfig::new(Some("ai-".into()))
        .unwrap()
        .with_allowed_scopes(vec![TokenScope::Read]);
    let vm_cfg = McpConfig::new(Some("ai-".into()))
        .unwrap()
        .with_allowed_scopes(vec![TokenScope::Read, TokenScope::Vm]);

    let node_res = call_tool(
        &transport,
        &ro_cfg,
        "get_node_metrics",
        json!({ "node_id": "kvm-1", "limit": 60 }),
    )
    .await;
    assert!(!node_res.is_error);
    assert_eq!(json_of(&node_res)["points"][0]["ws_rtt_ms"], 4);

    let mach_res = call_tool(
        &transport,
        &ro_cfg,
        "get_machine_metrics",
        json!({ "machine": "ai-vm", "limit": 30 }),
    )
    .await;
    assert!(!mach_res.is_error);
    assert_eq!(
        json_of(&mach_res)["points"][0]["disk_used_bytes"],
        5_368_709_120_u64
    );

    for (cfg, tool, args) in [
        (
            &ro_cfg,
            "get_machine_metrics",
            json!({ "machine": "prod-vm" }),
        ),
        (
            &vm_cfg,
            "move_machine",
            json!({ "machine": "prod-vm", "target_node_id": "kvm-2" }),
        ),
        (
            &ro_cfg,
            "move_machine",
            json!({ "machine": "ai-vm", "target_node_id": "kvm-2" }),
        ),
        (
            &ro_cfg,
            "get_node_metrics",
            json!({ "node_id": "kvm-1", "limit": 0 }),
        ),
        (
            &vm_cfg,
            "move_machine",
            json!({ "machine": "ai-vm", "target_node_id": "   " }),
        ),
    ] {
        assert!(
            call_tool(&transport, cfg, tool, args).await.is_error,
            "{tool}"
        );
    }

    let move_res = call_tool(&transport, &vm_cfg, "move_machine", json!({ "machine": "ai-vm", "target_node_id": "kvm-2", "keep_running": true, "wait": true })).await;
    assert!(!move_res.is_error, "{move_res:?}");
    let body = transport.last_body(HttpMethod::Post, "/move");
    assert_eq!(body["target_node_id"], "kvm-2");
    assert_eq!(body["keep_running"], true);
    let parsed = json_of(&move_res);
    assert_eq!(parsed["job"]["state"], "succeeded");
    assert_eq!(parsed["machine"]["node_id"], "kvm-2");
    assert_eq!(parsed["logs"][0]["message"], "Restored on kvm-2");
}

#[tokio::test]
async fn list_nodes_and_get_job_expose_read_only_node_update_fields() {
    let job_id = Uuid::new_v4();
    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/nodes") => Ok(json!([{
            "id": "kvm-1", "name": "KVM 1", "provider": "libvirt", "arch": "x86_64",
            "supported_os": ["linux", "windows"], "status": "online", "draining": true,
            "schedulable": true, "memory_reserve_mib": 4096, "labels": [],
            "capabilities": { "remote_update": true }, "version": "0.3.2",
            "version_status": "update_available", "last_seen_at": "2026-01-01T00:00:00Z",
            "update_policy": "auto", "target_triple": "x86_64-unknown-linux-gnu",
            "update_state": "staging", "target_version": "0.4.0", "active_update_job_id": job_id
        }])),
        (HttpMethod::Get, p) if p == format!("/api/jobs/{job_id}") => Ok(json!({
            "id": job_id, "kind": "update_node", "state": "running", "machine_id": null,
            "message": "Downloading lab-node v0.4.0", "progress": 0.4,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:01Z"
        })),
        _ => panic!("unexpected request: {method:?} {path}"),
    });
    let ro_cfg = McpConfig::default().with_allowed_scopes(vec![TokenScope::Read]);

    let node =
        json_of(&call_tool(&transport, &ro_cfg, "list_nodes", json!({})).await)["nodes"][0].clone();
    assert_eq!(node["capabilities"]["remote_update"], true);
    assert_eq!(node["update_policy"], "auto");
    assert_eq!(node["target_triple"], "x86_64-unknown-linux-gnu");
    assert_eq!(node["update_state"], "staging");
    assert_eq!(node["target_version"], "0.4.0");
    assert_eq!(node["active_update_job_id"], job_id.to_string());

    let parsed_job = json_of(
        &call_tool(
            &transport,
            &ro_cfg,
            "get_job",
            json!({ "job_id": job_id.to_string() }),
        )
        .await,
    );
    assert_eq!(parsed_job["kind"], "update_node");
    assert!(parsed_job.get("user_id").is_none());
}

#[tokio::test]
async fn create_list_and_move_support_labels_tags_groups_visibility_and_isolated_override() {
    let defs = crate::schema::tool_definitions();
    let has_prop = |tool: &str, prop: &str| {
        defs.iter().find(|d| d.name == tool).unwrap().input_schema["properties"]
            .get(prop)
            .is_some()
    };
    for tool in ["create_machine", "create_machines"] {
        for field in ["node_labels", "tags", "group_id", "visibility"] {
            assert!(has_prop(tool, field), "{tool} missing {field}");
        }
    }
    assert!(has_prop("list_machines", "group_id") && has_prop("list_machines", "tag"));
    assert!(has_prop("move_machine", "force_break_isolated"));

    let (gid, mid, jid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut m1 = sample_machine(mid, "qa-box");
    m1.group_id = Some(gid);
    m1.tags = vec!["qa".into(), "env-staging".into()];
    let m_list = vec![m1.clone(), sample_machine(Uuid::new_v4(), "other-box")];

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/catalog") => Ok(sample_catalog()),
        (HttpMethod::Get, p) if p.starts_with("/api/machines") => Ok(json!(m_list)),
        (HttpMethod::Post, "/api/machines") => Ok(
            json!({ "machine": m1, "job": sample_job(jid, "create_machine", "queued", Some(mid)) }),
        ),
        (HttpMethod::Post, "/api/machines/batch") => Ok(
            json!({ "machines": [{ "machine": m1, "job": sample_job(jid, "create_machine", "queued", Some(mid)) }] }),
        ),
        (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/move") => {
            Ok(sample_job(jid, "restore_machine", "queued", Some(mid)))
        }
        _ => panic!("unexpected request: {method:?} {path}"),
    });
    let cfg = McpConfig::default();

    assert!(
        !call_tool(
            &transport,
            &cfg,
            "create_machine",
            json!({
                "name": "qa-box", "os_variant": "ubuntu-24.04-server",
                "node_labels": ["gpu", "region=us-east"], "tags": ["QA", "env-staging"],
                "group_id": gid.to_string(), "visibility": "group", "wait": false
            })
        )
        .await
        .is_error
    );
    let req = transport.last_body(HttpMethod::Post, "/api/machines");
    assert_eq!(req["node_labels"], json!(["gpu", "region=us-east"]));
    assert_eq!(req["tags"], json!(["qa", "env-staging"]));
    assert_eq!(req["group_id"], gid.to_string());
    assert_eq!(req["visibility"], "group");

    assert!(
        !call_tool(
            &transport,
            &cfg,
            "create_machines",
            json!({
                "name": "qa-batch", "count": 2, "os_variant": "ubuntu-24.04-server",
                "node_labels": ["nvme"], "tags": ["batch"], "visibility": "private", "wait": false
            })
        )
        .await
        .is_error
    );
    let breq = transport.last_body(HttpMethod::Post, "/api/machines/batch");
    assert_eq!(breq["machine"]["node_labels"], json!(["nvme"]));
    assert_eq!(breq["machine"]["tags"], json!(["batch"]));
    assert_eq!(breq["machine"]["visibility"], "private");

    let list_res = call_tool(
        &transport,
        &cfg,
        "list_machines",
        json!({ "group_id": gid.to_string(), "tag": "ENV-STAGING" }),
    )
    .await;
    assert!(!list_res.is_error);
    let parsed = json_of(&list_res);
    assert_eq!(parsed["count"], 1);
    assert_eq!(parsed["machines"][0]["name"], "qa-box");
    let list_path = transport
        .take_calls()
        .into_iter()
        .rev()
        .find(|c| c.path.starts_with("/api/machines"))
        .unwrap()
        .path;
    assert!(
        list_path.contains(&format!("group_id={gid}")) && list_path.contains("tag=ENV-STAGING")
    );

    assert!(!call_tool(&transport, &cfg, "move_machine", json!({
        "machine": "qa-box", "target_node_id": "kvm-02", "keep_running": true, "force_break_isolated": true, "wait": false
    })).await.is_error);
    let mreq = transport.last_body(HttpMethod::Post, "/move");
    assert_eq!(mreq["target_node_id"], "kvm-02");
    assert_eq!(mreq["keep_running"], true);
    assert_eq!(mreq["force_break_isolated"], true);
}

#[tokio::test]
async fn battery_tools_and_create_machine_battery_options_work() {
    let mid = Uuid::new_v4();
    let jid = Uuid::new_v4();
    let m1 = sample_machine(mid, "lab-bat-1");
    let m1_list = m1.clone();
    let sample_state = lab_core::BatteryStateResponse::from_config(
        mid,
        lab_core::find_battery_preset("degraded").unwrap().config,
        true,
    );
    let sample_state_json = serde_json::to_value(&sample_state).unwrap();
    let sample_opts_json = serde_json::to_value(lab_core::BatteryOptions {
        presets: lab_core::battery_presets(),
        limits: lab_core::battery::limits(),
        available: true,
        reason: None,
    })
    .unwrap();

    let transport = MockTransport::json(move |method, path, _| match (method, path) {
        (HttpMethod::Get, "/api/battery-presets") => Ok(sample_opts_json.clone()),
        (HttpMethod::Get, "/api/catalog") => Ok(sample_catalog()),
        (HttpMethod::Get, p) if p.starts_with("/api/machines") && !p.contains(&mid.to_string()) => {
            Ok(json!([m1_list]))
        }
        (HttpMethod::Get, p) if p == format!("/api/machines/{mid}/battery") => {
            Ok(sample_state_json.clone())
        }
        (HttpMethod::Put, p) if p == format!("/api/machines/{mid}/battery") => {
            Ok(sample_state_json.clone())
        }
        (HttpMethod::Patch, p) if p == format!("/api/machines/{mid}/battery") => {
            Ok(sample_state_json.clone())
        }
        (HttpMethod::Post, "/api/machines") => Ok(json!({
            "machine": m1,
            "job": sample_job(jid, "create_machine", "queued", Some(mid)),
        })),
        _ => panic!("unexpected request: {method:?} {path}"),
    });
    let cfg = McpConfig::default();

    // 1. get_battery_presets
    let presets_res = call_tool(&transport, &cfg, "get_battery_presets", json!({})).await;
    assert!(!presets_res.is_error);
    let presets_json = json_of(&presets_res);
    assert_eq!(presets_json["presets"].as_array().unwrap().len(), 8);
    assert_eq!(presets_json["available"], true);

    // 2. get_battery
    let get_res = call_tool(
        &transport,
        &cfg,
        "get_battery",
        json!({ "machine": "lab-bat-1" }),
    )
    .await;
    assert!(!get_res.is_error);
    let get_json = json_of(&get_res);
    assert_eq!(get_json["health_percent"], 58.0);
    assert_eq!(get_json["hardware_attached"], true);

    // 3. set_battery with preset + explicit wear/cycle/identity fields
    let set_res = call_tool(
        &transport,
        &cfg,
        "set_battery",
        json!({
            "machine": "lab-bat-1",
            "enabled": true,
            "preset": "degraded",
            "charge_percent": 42.5,
            "health_percent": 55.0,
            "cycle_count": 950,
            "ac_online": false,
            "present": true,
            "state": "discharging",
            "rate_mw": 14000,
            "design_capacity_mwh": 60000,
            "voltage_mv": 11100,
            "design_voltage_mv": 11400,
            "warning_percent": 15,
            "low_percent": 5,
            "model": "BAT-X1",
            "serial": "SN-42",
            "chemistry": "LION",
            "oem": "Testlab"
        }),
    )
    .await;
    assert!(!set_res.is_error);
    let put_body = transport.last_body(HttpMethod::Put, "/battery");
    assert_eq!(put_body["enabled"], true);
    assert_eq!(put_body["preset"], "degraded");
    assert_eq!(put_body["charge_percent"], 42.5);
    assert_eq!(put_body["health_percent"], 55.0);
    assert_eq!(put_body["cycle_count"], 950);
    assert_eq!(put_body["state"], "discharging");
    assert_eq!(put_body["model"], "BAT-X1");

    // 4. update_battery rejects empty patch locally without calling transport
    let empty_patch = call_tool(
        &transport,
        &cfg,
        "update_battery",
        json!({ "machine": "lab-bat-1" }),
    )
    .await;
    assert!(empty_patch.is_error);
    assert!(text_of(&empty_patch).contains("preset"));
    assert!(transport.take_calls().is_empty());

    // 5. update_battery sends PATCH with live updates
    let patch_res = call_tool(
        &transport,
        &cfg,
        "update_battery",
        json!({
            "machine": "lab-bat-1",
            "charge_percent": 12.0,
            "ac_online": false,
            "health_percent": 40.0,
            "cycle_count": 1200
        }),
    )
    .await;
    assert!(!patch_res.is_error);
    let patch_body = transport.last_body(HttpMethod::Patch, "/battery");
    assert_eq!(patch_body["charge_percent"], 12.0);
    assert_eq!(patch_body["ac_online"], false);
    assert_eq!(patch_body["health_percent"], 40.0);
    assert_eq!(patch_body["cycle_count"], 1200);

    // 6. create_machine with battery_preset
    let create_preset = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "lab-bat-new",
            "os_variant": "ubuntu-24.04-server",
            "battery_preset": "worn_out",
            "wait": false
        }),
    )
    .await;
    assert!(!create_preset.is_error);
    let create_body = transport.last_body(HttpMethod::Post, "/api/machines");
    assert_eq!(create_body["battery"]["enabled"], true);
    assert_eq!(create_body["battery"]["preset"], "worn_out");

    // 7. create_machine with battery object + explicit fields
    let create_obj = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "lab-bat-obj",
            "os_variant": "ubuntu-24.04-server",
            "battery": { "enabled": true, "health_percent": 60.0, "cycle_count": 800 },
            "wait": false
        }),
    )
    .await;
    assert!(!create_obj.is_error);
    let create_obj_body = transport.last_body(HttpMethod::Post, "/api/machines");
    assert_eq!(create_obj_body["battery"]["health_percent"], 60.0);
    assert_eq!(create_obj_body["battery"]["cycle_count"], 800);

    // 8. create_machine rejects conflicting battery=false + battery_preset
    let conflict = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "lab-bat-bad",
            "os_variant": "ubuntu-24.04-server",
            "battery": false,
            "battery_preset": "degraded",
            "wait": false
        }),
    )
    .await;
    assert!(conflict.is_error);

    // 9. Scope enforcement: Read-only token can get_battery, refused on set_battery / update_battery
    let ro_cfg = McpConfig::default().with_allowed_scopes(vec![TokenScope::Read]);
    assert!(
        !call_tool(&transport, &ro_cfg, "get_battery_presets", json!({}))
            .await
            .is_error
    );
    assert!(
        call_tool(
            &transport,
            &ro_cfg,
            "set_battery",
            json!({ "machine": "lab-bat-1", "enabled": true })
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &ro_cfg,
            "update_battery",
            json!({ "machine": "lab-bat-1", "charge_percent": 50.0 })
        )
        .await
        .is_error
    );

    // 10. Prefix guardrail enforcement
    let prefixed_cfg = McpConfig::new(Some("e2e-".into())).unwrap();
    let refused = call_tool(
        &transport,
        &prefixed_cfg,
        "get_battery",
        json!({ "machine": "lab-bat-1" }),
    )
    .await;
    assert!(refused.is_error);
    assert!(text_of(&refused).contains("--prefix 'e2e-'"));
}
