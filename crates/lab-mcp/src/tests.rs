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
    path: String,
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

    fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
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
            path: path.to_owned(),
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
            path: path.to_owned(),
        });
        (self.binary_handler)(path)
    }
}

fn sample_machine(id: Uuid, name: &str) -> Machine {
    serde_json::from_value(json!({
        "id": id,
        "name": name,
        "owner_id": Uuid::nil(),
        "owner_login": "alice@example.com",
        "os": "linux",
        "os_variant": "ubuntu-24.04-desktop",
        "provider": "libvirt",
        "node_id": "local",
        "node_name": "local",
        "backend_ref": format!("tl-{name}"),
        "state": "running",
        "resources": {
            "vcpus": 4,
            "memory_mib": 4096,
            "disk_gib": 40
        },
        "ip_address": "192.168.122.10",
        "notes": "",
        "shared": false,
        "imported": false,
        "created_at": "2026-01-01T00:00:00Z",
        "state_changed_at": "2026-01-01T00:00:00Z",
        "expires_at": null
    }))
    .unwrap()
}

async fn rpc(transport: &MockTransport, config: &McpConfig, method: &str, params: Value) -> Value {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: method.into(),
        params: Some(params),
    };
    let resp = handle_request(transport, config, req).await.unwrap();
    resp.result.expect("expected JSON-RPC result")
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

#[tokio::test]
async fn initialize_returns_cua_guidance_and_profile_filtering_works() {
    let transport = noop_transport();

    // Full profile (default): 58 tools + CUA workflow instructions.
    let full_cfg = McpConfig::default();
    let init = rpc(
        &transport,
        &full_cfg,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    let instructions = init["instructions"].as_str().unwrap();
    assert!(instructions.contains("guest_exec"));
    assert!(instructions.contains("guest_ui_tree"));
    assert!(instructions.contains("guest_act"));
    assert!(instructions.contains("guest_type_secret"));
    assert!(instructions.contains("guest_request_human"));

    let full_tools = rpc(&transport, &full_cfg, "tools/list", json!({})).await;
    let full_arr = full_tools["tools"].as_array().unwrap();
    assert_eq!(full_arr.len(), 58);

    // Check camelCase ToolAnnotations serialization on wire JSON.
    let mouse_def = full_arr
        .iter()
        .find(|t| t["name"] == "guest_mouse")
        .unwrap();
    assert_eq!(mouse_def["annotations"]["readOnlyHint"], false);
    assert_eq!(mouse_def["annotations"]["destructiveHint"], false);
    assert_eq!(mouse_def["annotations"]["idempotentHint"], false);
    assert_eq!(mouse_def["annotations"]["openWorldHint"], false);

    let del_def = full_arr
        .iter()
        .find(|t| t["name"] == "delete_machine")
        .unwrap();
    assert_eq!(del_def["annotations"]["destructiveHint"], true);

    // Cua profile filters tools/list to focused 20-tool surface.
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

    // Infra profile filters tools/list to lifecycle/packs/nodes/images.
    let infra_cfg = McpConfig::default().with_profile(McpProfile::Infra);
    let infra_tools = rpc(&transport, &infra_cfg, "tools/list", json!({})).await;
    let infra_arr = infra_tools["tools"].as_array().unwrap();
    assert!(infra_arr.iter().any(|t| t["name"] == "create_machine"));
    assert!(infra_arr.iter().any(|t| t["name"] == "list_nodes"));
    assert!(!infra_arr.iter().any(|t| t["name"] == "guest_act"));
}

#[tokio::test]
async fn guest_screenshot_parses_headers_into_structured_content_and_passes_query_params() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |_, path, _| {
            if path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            Ok(Value::Null)
        }),
        Box::new(|_| {
            let mut headers = BTreeMap::new();
            headers.insert("content-type".into(), "image/webp".into());
            headers.insert("x-image-width".into(), "1280".into());
            headers.insert("x-image-height".into(), "800".into());
            headers.insert("x-full-width".into(), "2560".into());
            headers.insert("x-full-height".into(), "1600".into());
            headers.insert("x-logical-width".into(), "1280".into());
            headers.insert("x-logical-height".into(), "800".into());
            headers.insert("x-scale-factor".into(), "2.0".into());
            headers.insert("x-crop-x".into(), "100".into());
            headers.insert("x-crop-y".into(), "50".into());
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
            "machine": "cua-vm",
            "grid": true,
            "region": { "x": 100, "y": 50, "width": 640, "height": 400 },
            "max_long_edge": 1280,
            "format": "webp"
        }),
    )
    .await;

    assert!(!res.is_error, "{res:?}");
    assert_eq!(res.content.len(), 2);
    assert!(matches!(
        &res.content[0],
        ContentBlock::Image { mime_type, .. } if mime_type == "image/webp"
    ));

    let sc = res
        .structured_content
        .expect("screenshot must populate structuredContent");
    assert_eq!(sc["width"], 1280);
    assert_eq!(sc["height"], 800);
    assert_eq!(sc["full_width"], 2560);
    assert_eq!(sc["full_height"], 1600);
    assert_eq!(sc["logical_width"], 1280);
    assert_eq!(sc["logical_height"], 800);
    assert_eq!(sc["scale_factor"], 2.0);
    assert_eq!(sc["crop_x"], 100);
    assert_eq!(sc["crop_y"], 50);
    assert_eq!(sc["format"], "webp");

    let calls = transport.take_calls();
    let shot_call = calls
        .iter()
        .find(|c| c.path.contains("/screenshot"))
        .unwrap();
    assert!(shot_call.path.contains("grid=true"));
    assert!(shot_call.path.contains("x=100&y=50&w=640&h=400"));
    assert!(shot_call.path.contains("max_long_edge=1280"));
    assert!(shot_call.path.contains("format=webp"));
}

#[tokio::test]
async fn guest_ui_tree_defaults_to_yaml_with_structured_content() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path.ends_with("/ui-tree") {
                assert_eq!(body.unwrap()["format"], "yaml");
                return Ok(json!({
                    "epoch": 7,
                    "yaml": "window: \"Settings\" [active]\n  - e1 Button \"Apply\" (500, 320)\n",
                    "windows": [{
                        "title": "Settings",
                        "x": 0, "y": 0, "width": 1280, "height": 800,
                        "center_x": 640, "center_y": 400,
                        "active": true
                    }],
                    "elements": [{
                        "ref_id": "e1",
                        "name": "Apply",
                        "control_type": "Button",
                        "x": 460, "y": 305, "width": 80, "height": 30,
                        "center_x": 500, "center_y": 320,
                        "enabled": true,
                        "focused": false
                    }],
                    "truncated": false
                }));
            }
            Ok(Value::Null)
        }),
        Box::new(|_| unreachable!()),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_ui_tree",
        json!({ "machine": "cua-vm" }),
    )
    .await;

    assert!(!res.is_error, "{res:?}");
    match &res.content[0] {
        ContentBlock::Text { text } => {
            assert!(text.contains("e1 Button \"Apply\""));
        }
        other @ ContentBlock::Image { .. } => panic!("expected YAML text block, got {other:?}"),
    }
    let sc = res.structured_content.expect("expected structuredContent");
    assert_eq!(sc["epoch"], 7);
    assert_eq!(sc["truncated"], false);
    assert_eq!(sc["elements"][0]["ref_id"], "e1");
    assert_eq!(sc["windows"][0]["title"], "Settings");
}

#[tokio::test]
async fn guest_act_returns_image_block_and_structured_content_without_base64_bloat() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path.ends_with("/act") {
                let req = body.unwrap();
                assert_eq!(req["steps"].as_array().unwrap().len(), 2);
                assert_eq!(req["include_screenshot"], true);
                return Ok(json!({
                    "steps_executed": 2,
                    "failed_step": null,
                    "error": null,
                    "settle": {
                        "settled": true,
                        "changed_ratio": 0.04,
                        "elapsed_ms": 420
                    },
                    "screenshot_base64": "AQID",
                    "screenshot_meta": {
                        "width": 1280, "height": 800,
                        "full_width": 1280, "full_height": 800,
                        "logical_width": 1280, "logical_height": 800,
                        "scale_factor": 1.0,
                        "crop_x": 0, "crop_y": 0,
                        "format": "webp"
                    }
                }));
            }
            Ok(Value::Null)
        }),
        Box::new(|_| unreachable!()),
    );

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
            "include_screenshot": true,
            "format": "webp",
            "intent": "fill search box"
        }),
    )
    .await;

    assert!(!res.is_error, "{res:?}");
    assert_eq!(res.content.len(), 2);
    assert!(matches!(
        &res.content[0],
        ContentBlock::Image { data, mime_type } if data == "AQID" && mime_type == "image/webp"
    ));
    let sc = res.structured_content.expect("expected structuredContent");
    assert_eq!(sc["steps_executed"], 2);
    assert!(sc["failed_step"].is_null());
    assert_eq!(sc["settle"]["settled"], true);
    assert_eq!(sc["screenshot_meta"]["width"], 1280);
    assert!(sc.get("screenshot_base64").is_none());
}

#[tokio::test]
async fn new_cua_tools_dispatch_to_pinned_rest_routes_with_structured_outputs() {
    let mid = Uuid::new_v4();
    let approval_id = Uuid::new_v4();
    let rec_id = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/focus-window") {
                assert_eq!(body.unwrap()["title"], "Firefox");
                return Ok(json!({ "focused": true, "title": "Firefox" }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/release-inputs") {
                assert!(body.is_none());
                return Ok(Value::Null);
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/wait-for") {
                assert_eq!(body.unwrap()["condition"]["kind"], "port");
                return Ok(json!({
                    "matched": true,
                    "elapsed_ms": 350,
                    "detail": "port 8080 open"
                }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/type-secret") {
                assert_eq!(body.unwrap()["secret_ref"], "pack:app/password");
                assert_eq!(body.unwrap()["submit_enter"], true);
                return Ok(json!({ "typed": true }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/hitl/request") {
                return Ok(json!({
                    "id": approval_id,
                    "machine_id": mid,
                    "status": "pending",
                    "reason": "2FA code",
                    "console_url": format!("/machines/{mid}"),
                    "created_at": "2026-01-01T00:00:00Z",
                    "resolved_at": null,
                    "resolved_by": null
                }));
            }
            if method == HttpMethod::Get
                && path == format!("/api/machines/{mid}/hitl/{approval_id}")
            {
                return Ok(json!({
                    "id": approval_id,
                    "machine_id": mid,
                    "status": "approved",
                    "reason": "2FA code",
                    "console_url": format!("/machines/{mid}"),
                    "created_at": "2026-01-01T00:00:00Z",
                    "resolved_at": "2026-01-01T00:01:00Z",
                    "resolved_by": "alice@example.com"
                }));
            }
            if method == HttpMethod::Post
                && path == format!("/api/machines/{mid}/recordings/headless/start")
            {
                assert_eq!(body, Some(&json!({})));
                return Ok(json!({ "recording_id": rec_id }));
            }
            if method == HttpMethod::Post
                && path == format!("/api/machines/{mid}/recordings/headless/stop")
            {
                assert_eq!(body, Some(&json!({})));
                return Ok(json!({ "stopped": true }));
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{mid}/recordings") {
                return Ok(json!([{
                    "id": rec_id,
                    "machine_id": mid,
                    "machine_name": "cua-vm",
                    "started_by": "alice@example.com",
                    "started_at": "2026-01-01T00:00:00Z",
                    "ended_at": null,
                    "duration_secs": null,
                    "size_bytes": 128,
                    "protocol": "vnc",
                    "capped": false
                }]));
            }
            if method == HttpMethod::Get && path == format!("/api/recordings/{rec_id}/trajectory") {
                return Ok(json!([{
                    "seq": 1,
                    "ts_ms": 1_733_961_600_000_i64,
                    "actor": "lab_1234",
                    "tool": "guest_act",
                    "intent": "click submit",
                    "args_redacted": { "steps": 1 },
                    "settled": true
                }]));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/keys") {
                let req = body.unwrap();
                assert_eq!(req["action"], json!({ "hold": { "hold_ms": 250 } }));
                assert_eq!(req["unicode_mode"], "clipboard");
                return Ok(json!({ "events_sent": 1 }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/mouse") {
                let req = body.unwrap();
                assert_eq!(req["action"], "triple_click");
                assert_eq!(req["target_ref"], "e5");
                assert_eq!(req["epoch"], 3);
                assert_eq!(req["modifiers"], json!(["Shift"]));
                return Ok(json!({
                    "action": "triple_click",
                    "x": 300,
                    "y": 200,
                    "screen_width": 1280,
                    "screen_height": 800
                }));
            }
            panic!("unexpected request: {method:?} {path} body={body:?}");
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::default();

    let focus = call_tool(
        &transport,
        &cfg,
        "guest_focus_window",
        json!({ "machine": "cua-vm", "title": "Firefox" }),
    )
    .await;
    assert!(!focus.is_error);
    assert_eq!(focus.structured_content.unwrap()["focused"], true);

    let rel = call_tool(
        &transport,
        &cfg,
        "guest_release_inputs",
        json!({ "machine": "cua-vm" }),
    )
    .await;
    assert!(!rel.is_error);
    assert_eq!(rel.structured_content.unwrap()["released"], true);

    let waited = call_tool(
        &transport,
        &cfg,
        "guest_wait_for",
        json!({
            "machine": "cua-vm",
            "condition": { "kind": "port", "port": 8080 },
            "timeout_ms": 5000
        }),
    )
    .await;
    assert!(!waited.is_error);
    assert_eq!(waited.structured_content.unwrap()["matched"], true);

    let secret = call_tool(
        &transport,
        &cfg,
        "guest_type_secret",
        json!({
            "machine": "cua-vm",
            "secret_ref": "pack:app/password",
            "submit_enter": true
        }),
    )
    .await;
    assert!(!secret.is_error);

    let req_hitl = call_tool(
        &transport,
        &cfg,
        "guest_request_human",
        json!({ "machine": "cua-vm", "reason": "2FA code" }),
    )
    .await;
    assert!(!req_hitl.is_error);
    assert_eq!(
        req_hitl.structured_content.as_ref().unwrap()["status"],
        "pending"
    );

    let chk_hitl = call_tool(
        &transport,
        &cfg,
        "guest_check_human",
        json!({ "machine": "cua-vm", "approval_id": approval_id.to_string() }),
    )
    .await;
    assert!(!chk_hitl.is_error);
    assert_eq!(
        chk_hitl.structured_content.as_ref().unwrap()["status"],
        "approved"
    );

    let rec_start = call_tool(
        &transport,
        &cfg,
        "guest_recording_start",
        json!({ "machine": "cua-vm" }),
    )
    .await;
    assert!(!rec_start.is_error);
    assert_eq!(
        rec_start.structured_content.unwrap()["recording_id"],
        rec_id.to_string()
    );

    let rec_stop = call_tool(
        &transport,
        &cfg,
        "guest_recording_stop",
        json!({ "machine": "cua-vm" }),
    )
    .await;
    assert!(!rec_stop.is_error);
    assert_eq!(rec_stop.structured_content.unwrap()["stopped"], true);

    let traj = call_tool(
        &transport,
        &McpConfig::default().with_allowed_scopes(vec![TokenScope::Read]),
        "get_trajectory",
        json!({ "recording_id": rec_id.to_string() }),
    )
    .await;
    assert!(!traj.is_error);
    let traj_sc = traj.structured_content.unwrap();
    assert_eq!(traj_sc["count"], 1);
    assert_eq!(traj_sc["events"][0]["tool"], "guest_act");

    let keys = call_tool(
        &transport,
        &cfg,
        "guest_send_keys",
        json!({
            "machine": "cua-vm",
            "keys": ["Space"],
            "action": "hold",
            "hold_ms": 250,
            "unicode_mode": "clipboard"
        }),
    )
    .await;
    assert!(!keys.is_error);

    let mouse = call_tool(
        &transport,
        &cfg,
        "guest_mouse",
        json!({
            "machine": "cua-vm",
            "action": "triple_click",
            "target_ref": "e5",
            "epoch": 3,
            "modifiers": ["Shift"]
        }),
    )
    .await;
    assert!(!mouse.is_error);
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
        let err = ClientError::Api {
            status,
            error: ApiError {
                code: code.into(),
                message: format!("failed with {code}"),
                hint: None,
                field: None,
            },
        };
        let res = CallToolResult::from_client_error(&err);
        assert!(res.is_error, "{code} must set is_error=true");
        let sc = res
            .structured_content
            .expect("recoverable CUA error must include structuredContent");
        assert_eq!(sc["code"], code);
        assert_eq!(sc["status"], status);
        assert_eq!(sc["recoverable"], true);
        assert_eq!(sc["suggested_tool"], expected_tool);
        assert!(
            sc["hint"].as_str().is_some_and(|s| !s.is_empty()),
            "{code} missing hint"
        );
        match &res.content[0] {
            ContentBlock::Text { text } => {
                assert!(text.contains("Recovery:"), "{code}: {text}");
                assert!(text.contains(expected_tool), "{code}: {text}");
            }
            other @ ContentBlock::Image { .. } => {
                panic!("expected text error block, got {other:?}");
            }
        }
    }
}

#[tokio::test]
async fn clone_machine_forwards_warm_checkpoint_and_from_snapshot() {
    let mid = Uuid::new_v4();
    let cloned_id = Uuid::new_v4();
    let job_id = Uuid::new_v4();
    let machine = sample_machine(mid, "src-vm");
    let cloned = sample_machine(cloned_id, "fork-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/clone") {
                let req = body.unwrap();
                assert_eq!(req["name"], "fork-vm");
                assert_eq!(req["warm_checkpoint"], true);
                assert_eq!(req["from_snapshot"], "logged-in");
                return Ok(json!({
                    "machine": cloned,
                    "job": {
                        "id": job_id,
                        "kind": "clone",
                        "state": "queued",
                        "machine_id": cloned_id,
                        "user_id": Uuid::nil(),
                        "message": "Cloning",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }
                }));
            }
            panic!("unexpected request: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "clone_machine",
        json!({
            "machine": "src-vm",
            "name": "fork-vm",
            "from_snapshot": "logged-in",
            "warm_checkpoint": true,
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
}

#[tokio::test]
async fn guest_act_marks_failed_step_as_is_error_while_returning_fail_fast_screenshot() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path.ends_with("/act") {
                return Ok(json!({
                    "steps_executed": 1,
                    "failed_step": 1,
                    "error": "stale_ref: element e9 no longer exists",
                    "screenshot_base64": "AQID",
                    "screenshot_meta": {
                        "width": 1280, "height": 800,
                        "full_width": 1280, "full_height": 800,
                        "logical_width": 1280, "logical_height": 800,
                        "scale_factor": 1.0,
                        "crop_x": 0, "crop_y": 0,
                        "format": "png"
                    }
                }));
            }
            Ok(Value::Null)
        }),
        Box::new(|_| unreachable!()),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [
                { "action": "click", "x": 10, "y": 20 },
                { "action": "click", "target_ref": "e9", "epoch": 1 }
            ],
            "include_screenshot": true
        }),
    )
    .await;

    assert!(res.is_error);
    assert!(matches!(
        &res.content[0],
        ContentBlock::Image { mime_type, .. } if mime_type == "image/png"
    ));
    let sc = res.structured_content.unwrap();
    assert_eq!(sc["steps_executed"], 1);
    assert_eq!(sc["failed_step"], 1);
}

#[tokio::test]
async fn job_tools_enforce_prefix_and_non_imported_isolation() {
    let ok_mid = Uuid::new_v4();
    let foreign_mid = Uuid::new_v4();
    let imported_mid = Uuid::new_v4();

    let ok_machine = sample_machine(ok_mid, "e2e-web");
    let foreign_machine = sample_machine(foreign_mid, "prod-db");
    let mut imported_machine = sample_machine(imported_mid, "e2e-imported");
    imported_machine.imported = true;

    let ok_job_id = Uuid::new_v4();
    let foreign_job_id = Uuid::new_v4();
    let imported_job_id = Uuid::new_v4();
    let orphan_job_id = Uuid::new_v4();

    let make_job = |id: Uuid, mid: Option<Uuid>| {
        json!({
            "id": id,
            "kind": "start_machine",
            "state": "succeeded",
            "machine_id": mid,
            "user_id": Uuid::nil(),
            "message": "done",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        })
    };

    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path == format!("/api/machines/{ok_mid}") {
                return Ok(serde_json::to_value(&ok_machine).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{foreign_mid}") {
                return Ok(serde_json::to_value(&foreign_machine).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{imported_mid}") {
                return Ok(serde_json::to_value(&imported_machine).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{ok_job_id}") {
                return Ok(make_job(ok_job_id, Some(ok_mid)));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{foreign_job_id}") {
                return Ok(make_job(foreign_job_id, Some(foreign_mid)));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{imported_job_id}") {
                return Ok(make_job(imported_job_id, Some(imported_mid)));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{orphan_job_id}") {
                return Ok(make_job(orphan_job_id, None));
            }
            if method == HttpMethod::Get && path.starts_with(&format!("/api/jobs/{ok_job_id}/log"))
            {
                return Ok(json!([]));
            }
            if method == HttpMethod::Post && path == format!("/api/jobs/{ok_job_id}/cancel") {
                return Ok(make_job(ok_job_id, Some(ok_mid)));
            }
            panic!("disallowed or unexpected API call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    let unprefixed = McpConfig::default();

    for tool in ["get_job", "get_job_logs", "wait_for_job", "cancel_job"] {
        // Out-of-prefix job refused under --prefix.
        let r = call_tool(
            &transport,
            &prefixed,
            tool,
            json!({ "job_id": foreign_job_id.to_string() }),
        )
        .await;
        assert!(r.is_error, "{tool} must reject out-of-prefix job");

        // Orphan (no machine_id) job refused under --prefix.
        let r = call_tool(
            &transport,
            &prefixed,
            tool,
            json!({ "job_id": orphan_job_id.to_string() }),
        )
        .await;
        assert!(
            r.is_error,
            "{tool} must reject non-machine job under prefix"
        );

        // Imported-VM job refused even WITHOUT --prefix!
        let r = call_tool(
            &transport,
            &unprefixed,
            tool,
            json!({ "job_id": imported_job_id.to_string() }),
        )
        .await;
        assert!(r.is_error, "{tool} must reject imported-VM job");

        // In-prefix non-imported machine job succeeds.
        let r = call_tool(
            &transport,
            &prefixed,
            tool,
            json!({ "job_id": ok_job_id.to_string() }),
        )
        .await;
        assert!(!r.is_error, "{tool} should allow in-prefix job: {r:?}");
    }
}

#[tokio::test]
async fn get_trajectory_by_recording_id_enforces_prefix_and_non_imported_isolation() {
    let ok_mid = Uuid::new_v4();
    let foreign_mid = Uuid::new_v4();
    let imported_mid = Uuid::new_v4();

    let ok_machine = sample_machine(ok_mid, "e2e-web");
    let foreign_machine = sample_machine(foreign_mid, "prod-db");
    let mut imported_machine = sample_machine(imported_mid, "e2e-imported");
    imported_machine.imported = true;

    let ok_rec = Uuid::new_v4();
    let foreign_rec = Uuid::new_v4();
    let imported_rec = Uuid::new_v4();

    let machines = vec![ok_machine, foreign_machine, imported_machine];

    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(&machines).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{ok_mid}/recordings") {
                return Ok(json!([{
                    "id": ok_rec,
                    "machine_id": ok_mid,
                    "machine_name": "e2e-web",
                    "started_by": "alice@example.com",
                    "started_at": "2026-01-01T00:00:00Z",
                    "ended_at": null,
                    "duration_secs": null,
                    "size_bytes": 64,
                    "protocol": "vnc",
                    "capped": false
                }]));
            }
            if method == HttpMethod::Get && path == format!("/api/recordings/{ok_rec}/trajectory") {
                return Ok(json!([{
                    "seq": 1,
                    "ts_ms": 1_733_961_600_000_i64,
                    "actor": "lab_1234",
                    "tool": "guest_act",
                    "intent": "ok",
                    "args_redacted": {},
                    "settled": true
                }]));
            }
            if method == HttpMethod::Get
                && path == format!("/api/machines/{foreign_mid}/recordings")
            {
                return Ok(json!([{
                    "id": foreign_rec,
                    "machine_id": foreign_mid,
                    "machine_name": "prod-db",
                    "started_by": "alice@example.com",
                    "started_at": "2026-01-01T00:00:00Z",
                    "ended_at": null,
                    "duration_secs": null,
                    "size_bytes": 64,
                    "protocol": "vnc",
                    "capped": false
                }]));
            }
            panic!("disallowed or unexpected API call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    let unprefixed = McpConfig::default();

    // Out-of-prefix recording rejected without touching /api/recordings/{foreign_rec}/trajectory.
    let r = call_tool(
        &transport,
        &prefixed,
        "get_trajectory",
        json!({ "recording_id": foreign_rec.to_string() }),
    )
    .await;
    assert!(r.is_error, "must reject out-of-prefix recording");

    // Imported-VM recording rejected even when unprefixed.
    let r = call_tool(
        &transport,
        &unprefixed,
        "get_trajectory",
        json!({ "recording_id": imported_rec.to_string() }),
    )
    .await;
    assert!(r.is_error, "must reject imported-VM recording");

    // In-prefix non-imported recording succeeds.
    let r = call_tool(
        &transport,
        &prefixed,
        "get_trajectory",
        json!({ "recording_id": ok_rec.to_string() }),
    )
    .await;
    assert!(!r.is_error, "must allow in-prefix recording: {r:?}");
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
        let n = r.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected response line");
        serde_json::from_str::<Value>(&line).unwrap()
    }

    let transport = noop_transport();
    let cfg = McpConfig::default();

    let (mut cw, server_r) = tokio::io::duplex(64 * 1024);
    let (server_w, client_r) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        crate::serve_with_max_line_bytes(&transport, cfg, BufReader::new(server_r), server_w, 256)
            .await
    });
    let mut reader = BufReader::new(client_r);

    // 1. Malformed JSON -> -32700 Parse error.
    let resp = send_recv(&mut cw, &mut reader, "{not-valid-json").await;
    assert_eq!(resp["error"]["code"], crate::protocol::PARSE_ERROR);
    assert!(resp["id"].is_null());

    // 2. Valid JSON, not a request object -> -32600 Invalid Request.
    let resp = send_recv(&mut cw, &mut reader, "[]").await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);

    // 3. Valid JSON object missing `method` -> -32600 Invalid Request preserving valid `id`.
    let resp = send_recv(&mut cw, &mut reader, r#"{"jsonrpc":"2.0","id":7}"#).await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);
    assert_eq!(resp["id"], 7);

    // 4. Explicit `"id": null` is NOT treated as a silent notification -> -32600 Invalid Request.
    let resp = send_recv(
        &mut cw,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
    )
    .await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);
    assert!(resp["id"].is_null());

    // 5. Oversized frame (>256 bytes) is drained safely -> -32600 Invalid Request, and server stays healthy.
    let huge = format!(
        r#"{{"jsonrpc":"2.0","id":9,"method":"{}"}}"#,
        "x".repeat(600)
    );
    let resp = send_recv(&mut cw, &mut reader, &huge).await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);

    // 6. True notification (no `id`) produces no response; subsequent `ping` still succeeds!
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

    drop(cw);
    drop(reader);
    task.await.unwrap().unwrap();
}

#[test]
fn extract_logs_zip_skips_binaries_without_consuming_text_budget() {
    use std::io::Write as _;

    let mut raw = Vec::new();
    {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut raw));
        let opts = zip::write::SimpleFileOptions::default();
        // Write 5 binary files of 64 KiB each (320 KiB total > 256 KiB text budget).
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
    assert!(
        !extracted.truncated,
        "skipped binaries must not trip truncated"
    );
    assert_eq!(
        extracted.total_extracted_bytes,
        "INFO service healthy\n".len()
    );
    let log = extracted
        .files
        .iter()
        .find(|f| f.path == "app.log")
        .expect("app.log present");
    assert_eq!(log.text.as_deref(), Some("INFO service healthy\n"));
    assert!(log.note.is_none());
}

#[test]
fn resolve_pack_profile_rejects_cross_pack_name_collision_and_empty_query() {
    let make_profile = |id: Uuid, pack_slug: &str, name: &str| -> lab_core::PackProfile {
        serde_json::from_value(json!({
            "id": id,
            "pack_id": Uuid::new_v4(),
            "pack_slug": pack_slug,
            "name": name,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    };

    let p1 = make_profile(Uuid::new_v4(), "pack-a", "default");
    let p2 = make_profile(Uuid::new_v4(), "pack-b", "default");
    let p2_id = p2.id;
    let profiles = vec![p1, p2];

    // Empty / whitespace query must never match via starts_with("").
    assert!(crate::helpers::resolve_pack_profile(&profiles[..1], Some("")).is_err());
    assert!(crate::helpers::resolve_pack_profile(&profiles[..1], Some("   ")).is_err());

    // Duplicate name across packs must return ambiguity error instead of silently picking first.
    let err = crate::helpers::resolve_pack_profile(&profiles, Some("default")).unwrap_err();
    assert!(err.message().contains("more than one"), "{err:?}");

    // Exact UUID disambiguates cleanly.
    let resolved =
        crate::helpers::resolve_pack_profile(&profiles, Some(&p2_id.to_string())).unwrap();
    assert_eq!(resolved.id, p2_id);
}

#[tokio::test]
async fn guest_exec_and_guest_act_enforce_timeout_validation_and_max_sync_wait_cap() {
    let mid = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/exec") {
                let req = body.unwrap();
                assert_eq!(
                    req["timeout_secs"], 45,
                    "guest_exec timeout must be capped to max_sync_wait_secs"
                );
                return Ok(json!({
                    "exit_code": 0,
                    "stdout": "ok\n",
                    "stderr": "",
                    "truncated": false
                }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/act") {
                let req = body.unwrap();
                assert_eq!(
                    req["settle"]["timeout_ms"], 5000,
                    "guest_act settle.timeout_ms must be capped to remaining max_sync_wait_secs"
                );
                return Ok(json!({
                    "steps_executed": 1,
                    "failed_step": null,
                    "error": null
                }));
            }
            panic!("unexpected request: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let capped = McpConfig::default().with_max_sync_wait_secs(45);

    // Invalid guest_exec timeout_secs = 0 rejected locally.
    let bad = call_tool(
        &transport,
        &capped,
        "guest_exec",
        json!({ "machine": "cua-vm", "command": "true", "timeout_secs": 0 }),
    )
    .await;
    assert!(bad.is_error);

    // Valid timeout_secs = 300 capped to 45s.
    let ok_exec = call_tool(
        &transport,
        &capped,
        "guest_exec",
        json!({ "machine": "cua-vm", "command": "true", "timeout_secs": 300 }),
    )
    .await;
    assert!(!ok_exec.is_error, "{ok_exec:?}");

    // guest_act with 40s sleep + 60s settle under 45s cap -> settle capped to 5000ms.
    let ok_act = call_tool(
        &transport,
        &capped,
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [{ "action": "sleep", "ms": 40_000 }],
            "settle": { "timeout_ms": 60_000 }
        }),
    )
    .await;
    assert!(!ok_act.is_error, "{ok_act:?}");
}
