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

    // Full profile (default): 65 tools + CUA workflow instructions.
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
    assert_eq!(full_arr.len(), 65);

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

    // Infra profile filters tools/list to lifecycle/packs/nodes/images/media.
    let infra_cfg = McpConfig::default().with_profile(McpProfile::Infra);
    let infra_tools = rpc(&transport, &infra_cfg, "tools/list", json!({})).await;
    let infra_arr = infra_tools["tools"].as_array().unwrap();
    assert!(infra_arr.iter().any(|t| t["name"] == "create_machine"));
    assert!(infra_arr.iter().any(|t| t["name"] == "attach_media"));
    assert!(infra_arr.iter().any(|t| t["name"] == "eject_media"));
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

#[tokio::test]
async fn list_machines_never_returns_imported() {
    let normal_in = sample_machine(Uuid::new_v4(), "e2e-web");
    let normal_out = sample_machine(Uuid::new_v4(), "prod-db");
    let mut imported_in = sample_machine(Uuid::new_v4(), "e2e-imp");
    imported_in.imported = true;
    let mut imported_out = sample_machine(Uuid::new_v4(), "prod-imp");
    imported_out.imported = true;

    let all = vec![normal_in, normal_out, imported_in, imported_out];
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                return Ok(serde_json::to_value(&all).unwrap());
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    // 1. No prefix: imported machines must still be filtered out.
    let r = call_tool(
        &transport,
        &McpConfig::default(),
        "list_machines",
        json!({}),
    )
    .await;
    assert!(!r.is_error);
    let text = match &r.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["count"], 2);
    let names: Vec<&str> = parsed["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["e2e-web", "prod-db"]);

    // 2. Prefix set with in_prefix_only=false: imported machines still excluded.
    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();
    let r = call_tool(
        &transport,
        &prefixed,
        "list_machines",
        json!({ "in_prefix_only": false }),
    )
    .await;
    assert!(!r.is_error);
    let text = match &r.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["count"], 2);
    assert!(
        parsed["machines"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["imported"] == false)
    );

    // 3. Prefix set with default in_prefix_only=true: only in-prefix non-imported returned.
    let r = call_tool(&transport, &prefixed, "list_machines", json!({})).await;
    assert!(!r.is_error);
    let text = match &r.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["count"], 1);
    assert_eq!(parsed["machines"][0]["name"], "e2e-web");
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
    let mut out_imported = sample_machine(out_imported_id, "secret-corp-vm");
    out_imported.imported = true;
    // Out-of-prefix machine whose name is a 4-char hex string matching `in_prefix_id`'s prefix.
    let out_hex_name = sample_machine(out_hex_name_id, "cafe");
    let mut in_imported = sample_machine(in_imported_id, "e2e-legacy");
    in_imported.imported = true;

    let all = vec![
        in_prefix.clone(),
        out_imported.clone(),
        out_hex_name.clone(),
        in_imported.clone(),
    ];
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(&all).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{out_imported_id}") {
                return Ok(serde_json::to_value(&out_imported).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{in_imported_id}") {
                return Ok(serde_json::to_value(&in_imported).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{missing_id}") {
                return Err(ClientError::Api {
                    status: 404,
                    error: ApiError {
                        code: "not_found".into(),
                        message: "machine not found".into(),
                        hint: None,
                        field: None,
                    },
                });
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{in_prefix_id}") {
                return Ok(serde_json::to_value(&in_prefix).unwrap());
            }
            if method == HttpMethod::Get
                && path == format!("/api/machines/{in_prefix_id}/snapshots")
            {
                return Ok(json!([]));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs?machine_id={in_prefix_id}") {
                return Ok(json!([]));
            }
            panic!("unexpected request: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let prefixed = McpConfig::new(Some("e2e-".into())).unwrap();

    // 1. Out-of-prefix imported UUID must NOT leak its name and must match the nonexistent-UUID
    // error template (closing the UUID existence oracle).
    let out_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": out_imported_id.to_string() }),
    )
    .await;
    assert!(out_res.is_error);
    let out_text = match &out_res.content[0] {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    assert!(
        !out_text.contains("secret-corp-vm"),
        "must not leak out-of-prefix imported machine name: {out_text}"
    );
    assert!(
        !out_text.contains("imported"),
        "must not leak imported status for out-of-prefix machine: {out_text}"
    );

    let missing_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": missing_id.to_string() }),
    )
    .await;
    assert!(missing_res.is_error);
    let missing_text = match &missing_res.content[0] {
        ContentBlock::Text { text } => text.clone(),
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    assert_eq!(
        out_text.replace(&out_imported_id.to_string(), "<ID>"),
        missing_text.replace(&missing_id.to_string(), "<ID>"),
        "out-of-prefix UUID and nonexistent UUID must produce identical error templates"
    );

    // 2. Out-of-prefix hex name "cafe" must NOT shadow in-prefix UUID prefix `cafe1234-...`.
    let shadow_res = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": "cafe" }),
    )
    .await;
    assert!(
        !shadow_res.is_error,
        "out-of-prefix hex name 'cafe' must not shadow in-prefix UUID prefix: {shadow_res:?}"
    );
    let shadow_text = match &shadow_res.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    assert!(shadow_text.contains("e2e-web"));

    // 3. In-prefix imported machine is refused with transport-neutral "MCP" wording.
    let in_imp = call_tool(
        &transport,
        &prefixed,
        "get_machine",
        json!({ "machine": in_imported_id.to_string() }),
    )
    .await;
    assert!(in_imp.is_error);
    let in_imp_text = match &in_imp.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    assert!(in_imp_text.contains("imported machine"));
    assert!(!in_imp_text.contains("labctl mcp"));
}

#[tokio::test]
async fn list_packs_and_runbooks_accept_mac_os_filter() {
    let transport = MockTransport::new(
        Box::new(|method, path, _| {
            if method == HttpMethod::Get && path == "/api/packs" {
                return Ok(json!([]));
            }
            if method == HttpMethod::Get && path == "/api/runbooks" {
                return Ok(json!([]));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );
    let cfg = McpConfig::default();
    let packs = call_tool(&transport, &cfg, "list_packs", json!({ "os": "mac_os" })).await;
    assert!(!packs.is_error, "{packs:?}");
    let rbs = call_tool(&transport, &cfg, "list_runbooks", json!({ "os": "mac_os" })).await;
    assert!(!rbs.is_error, "{rbs:?}");
}

#[tokio::test]
async fn cua_recovery_preserves_specific_codes_from_conflict_capacity_and_guest_act_fail_fast() {
    // 1. Live labd sends code="conflict" with specific message prefixes (stale_ref:, window_not_found:, etc.).
    for (msg_prefix, expected_code, expected_tool) in [
        (
            "stale_ref: UI tree epoch 1 is stale",
            "stale_ref",
            "guest_ui_tree",
        ),
        (
            "window_not_found: no visible desktop window matched",
            "window_not_found",
            "guest_ui_tree",
        ),
        (
            "hitl_paused: machine is paused pending human approval",
            "hitl_paused",
            "guest_check_human",
        ),
        ("vm_locked: desktop is locked", "vm_locked", "guest_unlock"),
        (
            "settle_timeout: framebuffer did not settle",
            "settle_timeout",
            "guest_screenshot",
        ),
    ] {
        let err = ClientError::Api {
            status: 409,
            error: ApiError {
                code: "conflict".into(),
                message: msg_prefix.into(),
                hint: None,
                field: None,
            },
        };
        let res = CallToolResult::from_client_error(&err);
        assert!(res.is_error);
        let sc = res.structured_content.unwrap();
        assert_eq!(sc["code"], expected_code, "must preserve {expected_code}");
        assert_eq!(sc["recoverable"], true);
        assert_eq!(sc["suggested_tool"], expected_tool);
    }

    // 2. 409 capacity maps to host_capacity (not get_machine).
    let cap_err = ClientError::Api {
        status: 409,
        error: ApiError {
            code: "capacity".into(),
            message: "not enough RAM".into(),
            hint: None,
            field: None,
        },
    };
    let cap_res = CallToolResult::from_client_error(&cap_err);
    assert!(cap_res.is_error);
    let cap_sc = cap_res.structured_content.unwrap();
    assert_eq!(cap_sc["code"], "capacity");
    assert_eq!(cap_sc["recoverable"], true);
    assert_eq!(cap_sc["suggested_tool"], "host_capacity");

    // 3. guest_act fail-fast response with "stale_ref: ..." attaches recovery hints.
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
                    "error": "stale_ref: element e9 no longer exists"
                }));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );
    let act_res = call_tool(
        &transport,
        &McpConfig::default(),
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [{ "action": "click", "target_ref": "e9", "epoch": 1 }]
        }),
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
    let mid = Uuid::new_v4();
    let rec_id = Uuid::new_v4();
    let machine = sample_machine(mid, "cua-vm");
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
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
                    "size_bytes": 64,
                    "protocol": "vnc",
                    "capped": false
                }]));
            }
            if method == HttpMethod::Get
                && path == format!("/api/machines/{mid}/trajectory?limit=25")
            {
                return Ok(json!([]));
            }
            if method == HttpMethod::Get
                && path == format!("/api/recordings/{rec_id}/trajectory?limit=50")
            {
                return Ok(json!([]));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );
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

    let r1 = call_tool(
        &transport,
        &cfg,
        "get_trajectory",
        json!({ "machine": "cua-vm", "limit": 25 }),
    )
    .await;
    assert!(!r1.is_error, "{r1:?}");

    let r2 = call_tool(
        &transport,
        &cfg,
        "get_trajectory",
        json!({ "recording_id": rec_id.to_string(), "limit": 50 }),
    )
    .await;
    assert!(!r2.is_error, "{r2:?}");
}

#[tokio::test]
async fn check_pack_health_cached_propagates_api_error() {
    let mid = Uuid::new_v4();
    let pack_id = Uuid::new_v4();
    let machine = sample_machine(mid, "e2e-web");
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?all=true") {
                return Ok(serde_json::to_value(vec![machine.clone()]).unwrap());
            }
            if method == HttpMethod::Get && path == "/api/packs" {
                return Ok(json!([{
                    "id": pack_id,
                    "slug": "demo-pack",
                    "name": "Demo Pack",
                    "description": "",
                    "supported_os": ["linux"],
                    "source": "builtin",
                    "profile_count": 0,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }]));
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{mid}/packs") {
                return Err(ClientError::Api {
                    status: 500,
                    error: ApiError {
                        code: "internal".into(),
                        message: "database unavailable".into(),
                        hint: None,
                        field: None,
                    },
                });
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "check_pack_health",
        json!({ "machine": "e2e-web", "pack": "demo-pack", "cached": true }),
    )
    .await;
    assert!(
        res.is_error,
        "cached check_pack_health must propagate API errors instead of returning pack=null"
    );
}

#[tokio::test]
async fn create_machines_poll_error_preserves_created_machine_and_job_ids() {
    let m1_id = Uuid::new_v4();
    let m2_id = Uuid::new_v4();
    let j1_id = Uuid::new_v4();
    let j2_id = Uuid::new_v4();
    let m1 = sample_machine(m1_id, "batch-1");
    let m2 = sample_machine(m2_id, "batch-2");

    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path == "/api/catalog" {
                return Ok(json!({
                    "os": [{
                        "id": "ubuntu-24.04-server",
                        "os": "linux",
                        "name": "Ubuntu 24.04 Server",
                        "description": "",
                        "available": true,
                        "minutes": 2,
                        "min": { "vcpus": 1, "memory_mib": 1024, "disk_gib": 16 }
                    }],
                    "presets": [{
                        "id": "small",
                        "os": "linux",
                        "vcpus": 2,
                        "memory_mib": 2048,
                        "disk_gib": 20
                    }],
                    "media": []
                }));
            }
            if method == HttpMethod::Post && path == "/api/machines/batch" {
                return Ok(json!({
                    "machines": [
                        {
                            "machine": m1,
                            "job": {
                                "id": j1_id,
                                "kind": "create_machine",
                                "state": "queued",
                                "machine_id": m1_id,
                                "user_id": Uuid::nil(),
                                "message": "Creating",
                                "created_at": "2026-01-01T00:00:00Z",
                                "updated_at": "2026-01-01T00:00:00Z"
                            }
                        },
                        {
                            "machine": m2,
                            "job": {
                                "id": j2_id,
                                "kind": "create_machine",
                                "state": "queued",
                                "machine_id": m2_id,
                                "user_id": Uuid::nil(),
                                "message": "Creating",
                                "created_at": "2026-01-01T00:00:00Z",
                                "updated_at": "2026-01-01T00:00:00Z"
                            }
                        }
                    ]
                }));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{j1_id}") {
                return Ok(json!({
                    "id": j1_id,
                    "kind": "create_machine",
                    "state": "succeeded",
                    "machine_id": m1_id,
                    "user_id": Uuid::nil(),
                    "message": "Ready",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }));
            }
            if method == HttpMethod::Get && path.starts_with(&format!("/api/jobs/{j1_id}/log")) {
                return Ok(json!([]));
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{m1_id}") {
                return Ok(serde_json::to_value(&m1).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{j2_id}") {
                return Err(ClientError::local("simulated poll timeout", None));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let res = call_tool(
        &transport,
        &McpConfig::default(),
        "create_machines",
        json!({
            "name": "batch",
            "count": 2,
            "os_variant": "ubuntu-24.04-server",
            "wait": true
        }),
    )
    .await;
    assert!(res.is_error);
    let text = match &res.content[0] {
        ContentBlock::Text { text } => text,
        ContentBlock::Image { .. } => panic!("expected text"),
    };
    let payload: Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["machines"][0]["machine"]["id"], m1_id.to_string());
    assert_eq!(payload["pending"][0]["machine"]["id"], m2_id.to_string());
    assert_eq!(payload["pending"][0]["job"]["id"], j2_id.to_string());
}

#[tokio::test]
async fn guest_act_and_wait_for_reject_unknown_nested_fields() {
    let transport = noop_transport();
    let cfg = McpConfig::default();

    // guest_act scroll step with guest_mouse's `scroll_delta` instead of `delta_y`.
    let bad_scroll = call_tool(
        &transport,
        &cfg,
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [{ "action": "scroll", "scroll_delta": -5, "x": 100, "y": 200 }]
        }),
    )
    .await;
    assert!(bad_scroll.is_error);

    // guest_act settle with unknown field.
    let bad_settle = call_tool(
        &transport,
        &cfg,
        "guest_act",
        json!({
            "machine": "cua-vm",
            "steps": [{ "action": "sleep", "ms": 50 }],
            "settle": { "unknown_field": 123 }
        }),
    )
    .await;
    assert!(bad_settle.is_error);

    // guest_wait_for ui_element with unknown field `title`.
    let bad_ui = call_tool(
        &transport,
        &cfg,
        "guest_wait_for",
        json!({
            "machine": "cua-vm",
            "condition": { "kind": "ui_element", "title": "Save" }
        }),
    )
    .await;
    assert!(bad_ui.is_error);

    // guest_wait_for ui_element with all filters omitted.
    let empty_ui = call_tool(
        &transport,
        &cfg,
        "guest_wait_for",
        json!({
            "machine": "cua-vm",
            "condition": { "kind": "ui_element" }
        }),
    )
    .await;
    assert!(empty_ui.is_error);

    // guest_wait_for screen_settle with unknown nested settle field.
    let bad_wait_settle = call_tool(
        &transport,
        &cfg,
        "guest_wait_for",
        json!({
            "machine": "cua-vm",
            "condition": { "kind": "screen_settle", "settle": { "bogus": true } }
        }),
    )
    .await;
    assert!(bad_wait_settle.is_error);
}

#[tokio::test]
async fn stdio_serve_survives_invalid_utf8_validates_id_and_params_and_emits_progress() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    async fn read_json(r: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        let n = r.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected JSON-RPC line");
        serde_json::from_str(&line).unwrap()
    }

    let mid = Uuid::new_v4();
    let jid = Uuid::new_v4();
    let machine = sample_machine(mid, "e2e-web");
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path == format!("/api/machines/{mid}") {
                return Ok(serde_json::to_value(&machine).unwrap());
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{jid}") {
                return Ok(json!({
                    "id": jid,
                    "kind": "start_machine",
                    "state": "succeeded",
                    "machine_id": mid,
                    "user_id": Uuid::nil(),
                    "message": "Booted",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }));
            }
            if method == HttpMethod::Get && path.starts_with(&format!("/api/jobs/{jid}/log")) {
                return Ok(json!([]));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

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

    // 1. Invalid UTF-8 bytes -> -32700 Parse error, server stays alive.
    cw.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
    cw.flush().await.unwrap();
    let resp = read_json(&mut reader).await;
    assert_eq!(resp["error"]["code"], crate::protocol::PARSE_ERROR);
    assert!(resp["id"].is_null());

    // 2. Invalid jsonrpc version WITHOUT `id` -> -32600 with id: null.
    cw.write_all(b"{\"jsonrpc\":\"1.0\",\"method\":\"ping\"}\n")
        .await
        .unwrap();
    cw.flush().await.unwrap();
    let resp = read_json(&mut reader).await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);
    assert!(resp["id"].is_null());

    // 3. Invalid `id` type (boolean / object) -> -32600 with id: null.
    cw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":true,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    cw.flush().await.unwrap();
    let resp = read_json(&mut reader).await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);
    assert!(resp["id"].is_null());

    // 4. Invalid `params` primitive (number) -> -32600 preserving valid id.
    cw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\",\"params\":123}\n")
        .await
        .unwrap();
    cw.flush().await.unwrap();
    let resp = read_json(&mut reader).await;
    assert_eq!(resp["error"]["code"], crate::protocol::INVALID_REQUEST);
    assert_eq!(resp["id"], 42);

    // 5. `_meta.progressToken` emits `notifications/progress` before the tool result.
    let call_frame = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {
            "name": "wait_for_job",
            "arguments": { "job_id": jid.to_string() },
            "_meta": { "progressToken": "tok-1" }
        }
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
    assert!(saw_progress, "expected at least one notifications/progress");

    drop(cw);
    drop(reader);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn every_defined_tool_is_wired_in_dispatch() {
    let transport = noop_transport();
    let client = crate::transport::ApiClient::new(&transport);
    let cfg = McpConfig::default();
    for def in crate::schema::tool_definitions() {
        // Passing a non-object argument triggers argument validation AFTER required_scope & dispatch
        // routing? Instead pass an object with a known bogus field to prove dispatch matched `def.name`
        // (never returning DispatchOutcome::UnknownTool).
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
            "tool '{}' returned UnknownTool from tools::dispatch",
            def.name
        );
    }
}

#[tokio::test]
async fn rename_machine_sends_patch_and_enforces_prefix_and_validation() {
    let mid = Uuid::new_v4();
    let seen_body: std::sync::Arc<Mutex<Option<Value>>> = std::sync::Arc::new(Mutex::new(None));
    let seen_body_clone = seen_body.clone();

    let transport = MockTransport::new(
        Box::new(move |method, path, body| match (method, path) {
            (HttpMethod::Get, "/api/machines" | "/api/machines?all=true") => {
                Ok(json!([sample_machine(mid, "ai-old-vm")]))
            }
            (HttpMethod::Patch, p) if p == format!("/api/machines/{mid}") => {
                let b = body.cloned().unwrap_or(Value::Null);
                *seen_body_clone.lock().unwrap() = Some(b.clone());
                let new_name = b["name"].as_str().unwrap_or("ai-old-vm");
                Ok(serde_json::to_value(sample_machine(mid, new_name)).unwrap())
            }
            _ => Err(ClientError::local(
                format!("unexpected call: {method:?} {path}"),
                None,
            )),
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::new(Some("ai-".into())).unwrap();

    // 1. Empty / whitespace name is rejected locally before hitting the API.
    let res = call_tool(
        &transport,
        &cfg,
        "rename_machine",
        json!({ "machine": "ai-old-vm", "name": "   " }),
    )
    .await;
    assert!(res.is_error);
    assert!(transport.take_calls().is_empty());

    // 2. Target name outside --prefix is refused locally.
    let res = call_tool(
        &transport,
        &cfg,
        "rename_machine",
        json!({ "machine": "ai-old-vm", "name": "prod-vm" }),
    )
    .await;
    assert!(res.is_error);
    assert!(transport.take_calls().is_empty());

    // 3. Source machine outside --prefix is refused locally.
    let res = call_tool(
        &transport,
        &cfg,
        "rename_machine",
        json!({ "machine": "prod-vm", "name": "ai-new-vm" }),
    )
    .await;
    assert!(res.is_error);
    assert!(transport.take_calls().is_empty());

    // 4. Valid prefixed rename trims name, sends PATCH with ONLY `name` (no null notes/shared),
    //    and returns updated Machine JSON.
    let res = call_tool(
        &transport,
        &cfg,
        "rename_machine",
        json!({ "machine": "ai-old-vm", "name": "  ai-new-vm  " }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let body = seen_body.lock().unwrap().clone().unwrap();
    assert_eq!(body, json!({ "name": "ai-new-vm" }));
    let ContentBlock::Text { text } = &res.content[0] else {
        panic!("expected text content block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["name"], "ai-new-vm");
}

#[tokio::test]
async fn delete_image_enforces_custom_only_and_prefix_and_sends_delete() {
    let catalog_id = Uuid::new_v4();
    let other_custom_id = Uuid::new_v4();
    let prefixed_custom_id = Uuid::new_v4();
    let deleted_paths: std::sync::Arc<Mutex<Vec<String>>> = std::sync::Arc::new(Mutex::new(vec![]));
    let deleted_paths_clone = deleted_paths.clone();

    let images_json = json!([
        {
            "id": catalog_id,
            "catalog_id": "ubuntu-24.04-server",
            "kind": "golden",
            "name": "Ubuntu 24.04 Server",
            "path": "/var/lib/testlab/images/ubuntu.qcow2",
            "state": "ready",
            "size_bytes": 1024,
            "sha256": null,
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "baked_packs": []
        },
        {
            "id": other_custom_id,
            "catalog_id": "ubuntu-24.04-server",
            "kind": "golden",
            "name": "shared-base",
            "path": "/var/lib/testlab/images/custom-other.qcow2",
            "state": "ready",
            "size_bytes": 1024,
            "sha256": null,
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "custom": {
                "description": "",
                "os": "linux",
                "created_by": Uuid::nil(),
                "created_by_login": "alice@example.com",
                "source_machine_id": Uuid::nil(),
                "source_machine_name": "src",
                "disk_gib": 24
            },
            "baked_packs": []
        },
        {
            "id": prefixed_custom_id,
            "catalog_id": "ubuntu-24.04-server",
            "kind": "golden",
            "name": "ai-custom-base",
            "path": "/var/lib/testlab/images/custom-ai.qcow2",
            "state": "ready",
            "size_bytes": 1024,
            "sha256": null,
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "custom": {
                "description": "",
                "os": "linux",
                "created_by": Uuid::nil(),
                "created_by_login": "alice@example.com",
                "source_machine_id": Uuid::nil(),
                "source_machine_name": "ai-src",
                "disk_gib": 24
            },
            "baked_packs": []
        }
    ]);

    let transport = MockTransport::new(
        Box::new(move |method, path, _body| match (method, path) {
            (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
            (HttpMethod::Delete, p) if p.starts_with("/api/images/") => {
                deleted_paths_clone.lock().unwrap().push(p.to_owned());
                Ok(Value::Null)
            }
            _ => Err(ClientError::local(
                format!("unexpected call: {method:?} {path}"),
                None,
            )),
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::new(Some("ai-".into())).unwrap();

    // 1. Empty image query is rejected locally before hitting the API.
    let res = call_tool(&transport, &cfg, "delete_image", json!({ "image": "  " })).await;
    assert!(res.is_error);
    assert!(transport.take_calls().is_empty());

    // 2. Catalog image is refused locally (never sends DELETE).
    let res = call_tool(
        &transport,
        &cfg,
        "delete_image",
        json!({ "image": "Ubuntu 24.04 Server" }),
    )
    .await;
    assert!(res.is_error);
    assert!(deleted_paths.lock().unwrap().is_empty());

    // 3. Unprefixed custom image is refused locally under --prefix.
    let res = call_tool(
        &transport,
        &cfg,
        "delete_image",
        json!({ "image": "shared-base" }),
    )
    .await;
    assert!(res.is_error);
    assert!(deleted_paths.lock().unwrap().is_empty());

    // 4. Prefixed custom image succeeds and sends DELETE /api/images/{id}.
    let res = call_tool(
        &transport,
        &cfg,
        "delete_image",
        json!({ "image": "ai-custom-base" }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        *deleted_paths.lock().unwrap(),
        vec![format!("/api/images/{prefixed_custom_id}")]
    );
    let ContentBlock::Text { text } = &res.content[0] else {
        panic!("expected text content block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["deleted"], true);
    assert_eq!(parsed["id"], prefixed_custom_id.to_string());
    assert_eq!(parsed["name"], "ai-custom-base");
}

#[tokio::test]
async fn create_machine_iso_boot_and_hardware_payload() {
    let iso_id = Uuid::new_v4();
    let golden_same_name_id = Uuid::new_v4();
    let machine_id = Uuid::new_v4();
    let job_id = Uuid::new_v4();
    let captured_body: std::sync::Arc<Mutex<Option<Value>>> = std::sync::Arc::new(Mutex::new(None));
    let captured_clone = captured_body.clone();

    let images_json = json!([
        {
            "id": iso_id,
            "catalog_id": "custom",
            "kind": "iso",
            "name": "Debian 13",
            "path": "/var/lib/testlab/images/debian-13.iso",
            "state": "ready",
            "size_bytes": 650_000_000,
            "sha256": "abc123",
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "custom_iso": {
                "description": "Debian netinst",
                "os": "linux",
                "created_by": Uuid::nil(),
                "created_by_login": "alice@example.com"
            },
            "baked_packs": []
        },
        {
            "id": golden_same_name_id,
            "catalog_id": "custom",
            "kind": "golden",
            "name": "Debian 13",
            "path": "/var/lib/testlab/images/debian-13.qcow2",
            "state": "ready",
            "size_bytes": 4_000_000_000_u64,
            "sha256": "def456",
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "custom": {
                "description": "Installed Debian 13",
                "os": "linux",
                "created_by": Uuid::nil(),
                "created_by_login": "alice@example.com",
                "source_machine_id": Uuid::nil(),
                "source_machine_name": "deb-src",
                "disk_gib": 40,
                "boot_mode": "raw"
            },
            "baked_packs": []
        }
    ]);
    let catalog_json = json!({
        "os": [],
        "presets": [
            { "id": "small", "os": "linux", "vcpus": 2, "memory_mib": 2048, "disk_gib": 24 },
            { "id": "medium", "os": "linux", "vcpus": 4, "memory_mib": 4096, "disk_gib": 40 },
            { "id": "large", "os": "linux", "vcpus": 8, "memory_mib": 16384, "disk_gib": 80 }
        ],
        "media": []
    });
    let created_machine = sample_machine(machine_id, "deb-install");

    let transport = MockTransport::new(
        Box::new(move |method, path, body| match (method, path) {
            (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
            (HttpMethod::Get, "/api/catalog") => Ok(catalog_json.clone()),
            (HttpMethod::Post, "/api/machines") => {
                *captured_clone.lock().unwrap() = body.cloned();
                Ok(json!({
                    "machine": created_machine,
                    "job": {
                        "id": job_id,
                        "kind": "create_machine",
                        "state": "queued",
                        "machine_id": machine_id,
                        "user_id": Uuid::nil(),
                        "message": "Queued",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }
                }))
            }
            _ => Err(ClientError::local(
                format!("unexpected call: {method:?} {path}"),
                None,
            )),
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::default();

    // 1. ISO boot resolves the ISO even though a custom base image shares the name "Debian 13",
    //    allows omitting os_variant, and forwards all hardware/ISO fields.
    let res = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "deb-install",
            "iso_image_id": "Debian 13",
            "disk_bus": "sata",
            "secure_boot": true,
            "tpm": true,
            "attach_virtio_win": false,
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let body = captured_body.lock().unwrap().take().unwrap();
    assert_eq!(body["name"], "deb-install");
    assert_eq!(body["os"], "linux");
    assert_eq!(body["os_variant"], "custom-iso");
    assert_eq!(body["iso_image_id"], iso_id.to_string());
    assert!(body.get("base_image_id").is_none() || body["base_image_id"].is_null());
    assert_eq!(body["disk_bus"], "sata");
    assert_eq!(body["secure_boot"], true);
    assert_eq!(body["tpm"], true);
    assert_eq!(body["attach_virtio_win"], false);

    // 2. Cloning the raw custom base image ("catalog_id": "custom") resolves the golden image
    //    and picks 'medium' (40 GiB) to fit custom.disk_gib = 40 without needing os_variant.
    let res = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "deb-clone",
            "base_image_id": "Debian 13",
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let body = captured_body.lock().unwrap().take().unwrap();
    assert_eq!(body["os"], "linux");
    assert_eq!(body["os_variant"], "custom");
    assert_eq!(body["base_image_id"], golden_same_name_id.to_string());
    assert_eq!(body["size"], "medium");

    // 3. Rejects passing both base_image_id and iso_image_id, or packs with iso_image_id.
    let both = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "bad-both",
            "base_image_id": "Debian 13",
            "iso_image_id": "Debian 13",
            "wait": false
        }),
    )
    .await;
    assert!(both.is_error);

    let with_packs = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "bad-packs",
            "iso_image_id": "Debian 13",
            "packs": [{ "pack": "demo" }],
            "wait": false
        }),
    )
    .await;
    assert!(with_packs.is_error);
}

#[tokio::test]
async fn make_base_image_forwards_mode_field() {
    let mid = Uuid::new_v4();
    let img_id = Uuid::new_v4();
    let jid = Uuid::new_v4();
    let machine = sample_machine(mid, "iso-vm");
    let captured_modes: std::sync::Arc<Mutex<Vec<Value>>> = std::sync::Arc::new(Mutex::new(vec![]));
    let modes_clone = captured_modes.clone();

    let transport = MockTransport::new(
        Box::new(move |method, path, body| match (method, path) {
            (HttpMethod::Get, p) if p.starts_with("/api/machines") => {
                Ok(serde_json::to_value(vec![machine.clone()]).unwrap())
            }
            (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/make-image") => {
                modes_clone
                    .lock()
                    .unwrap()
                    .push(body.cloned().unwrap_or(Value::Null));
                Ok(json!({
                    "image": {
                        "id": img_id,
                        "catalog_id": "custom",
                        "kind": "golden",
                        "name": "Saved Raw",
                        "path": "/var/lib/testlab/images/saved.qcow2",
                        "state": "pending",
                        "size_bytes": null,
                        "sha256": null,
                        "managed": true,
                        "used_by": 0,
                        "used_by_names": [],
                        "job_id": jid,
                        "error": null,
                        "created_at": "2026-01-01T00:00:00Z",
                        "baked_packs": []
                    },
                    "job": {
                        "id": jid,
                        "kind": "make_image",
                        "state": "queued",
                        "machine_id": mid,
                        "user_id": Uuid::nil(),
                        "message": "Queued",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }
                }))
            }
            _ => Err(ClientError::local(
                format!("unexpected call: {method:?} {path}"),
                None,
            )),
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::default();

    // Explicit mode='raw'.
    let res = call_tool(
        &transport,
        &cfg,
        "make_base_image",
        json!({
            "machine": "iso-vm",
            "name": "Saved Raw",
            "mode": "raw",
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");

    // Omitted mode defaults to 'auto'.
    let res = call_tool(
        &transport,
        &cfg,
        "make_base_image",
        json!({
            "machine": "iso-vm",
            "name": "Saved Auto",
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");

    let bodies = captured_modes.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["mode"], "raw");
    assert_eq!(bodies[1]["mode"], "auto");
}

#[tokio::test]
async fn attach_media_and_eject_media_dispatch_and_validate() {
    let mid = Uuid::new_v4();
    let iso_id = Uuid::new_v4();
    let golden_id = Uuid::new_v4();
    let jid = Uuid::new_v4();
    let machine = sample_machine(mid, "ai-vm");
    let mut attached_machine = machine.clone();
    attached_machine.attached_media = vec![lab_core::AttachedMedia {
        target_dev: "sda".into(),
        image_id: Some(iso_id),
        image_name: Some("Alpine 3.21".into()),
        boot_order: Some(1),
    }];
    let attached_machine_for_get = attached_machine.clone();
    let ejected_machine = machine.clone();

    let captured_attach: std::sync::Arc<Mutex<Option<Value>>> =
        std::sync::Arc::new(Mutex::new(None));
    let captured_eject: std::sync::Arc<Mutex<Option<Value>>> =
        std::sync::Arc::new(Mutex::new(None));
    let attach_clone = captured_attach.clone();
    let eject_clone = captured_eject.clone();

    let images_json = json!([
        {
            "id": iso_id,
            "catalog_id": "custom",
            "kind": "iso",
            "name": "Alpine 3.21",
            "path": "/var/lib/testlab/images/alpine.iso",
            "state": "ready",
            "size_bytes": 200_000_000,
            "sha256": "111",
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "custom_iso": {
                "description": "",
                "os": "linux",
                "created_by": Uuid::nil(),
                "created_by_login": "alice@example.com"
            },
            "baked_packs": []
        },
        {
            "id": golden_id,
            "catalog_id": "ubuntu-24.04-server",
            "kind": "golden",
            "name": "Ubuntu Base",
            "path": "/var/lib/testlab/images/ubuntu.qcow2",
            "state": "ready",
            "size_bytes": 1024,
            "sha256": null,
            "managed": true,
            "used_by": 0,
            "used_by_names": [],
            "job_id": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "baked_packs": []
        }
    ]);

    let transport = MockTransport::new(
        Box::new(move |method, path, body| match (method, path) {
            (HttpMethod::Get, p) if p.starts_with("/api/machines?") => {
                Ok(serde_json::to_value(vec![machine.clone()]).unwrap())
            }
            (HttpMethod::Get, p) if p == format!("/api/machines/{mid}") => {
                Ok(serde_json::to_value(&attached_machine_for_get).unwrap())
            }
            (HttpMethod::Get, "/api/images") => Ok(images_json.clone()),
            (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/media") => {
                *attach_clone.lock().unwrap() = body.cloned();
                Ok(json!({
                    "id": jid,
                    "kind": "update_media",
                    "state": "queued",
                    "machine_id": mid,
                    "user_id": Uuid::nil(),
                    "message": "Attaching ISO",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }))
            }
            (HttpMethod::Get, p) if p == format!("/api/jobs/{jid}") => Ok(json!({
                "id": jid,
                "kind": "update_media",
                "state": "succeeded",
                "machine_id": mid,
                "user_id": Uuid::nil(),
                "message": "Attached",
                "progress": 1.0,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            })),
            (HttpMethod::Get, p) if p.starts_with(&format!("/api/jobs/{jid}/log")) => Ok(json!([])),
            (HttpMethod::Post, p) if p == format!("/api/machines/{mid}/media/eject") => {
                *eject_clone.lock().unwrap() = body.cloned();
                Ok(serde_json::to_value(&ejected_machine).unwrap())
            }
            _ => Err(ClientError::local(
                format!("unexpected call: {method:?} {path}"),
                None,
            )),
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::new(Some("ai-".into())).unwrap();

    // 1. Read-only token is refused on both attach_media and eject_media.
    let ro_cfg = cfg.clone().with_allowed_scopes(vec![TokenScope::Read]);
    let denied = call_tool(
        &transport,
        &ro_cfg,
        "attach_media",
        json!({ "machine": "ai-vm", "image": "Alpine 3.21" }),
    )
    .await;
    assert!(denied.is_error);
    let denied = call_tool(
        &transport,
        &ro_cfg,
        "eject_media",
        json!({ "machine": "ai-vm" }),
    )
    .await;
    assert!(denied.is_error);

    // 2. Passing a golden base image to attach_media is rejected locally.
    let wrong_kind = call_tool(
        &transport,
        &cfg,
        "attach_media",
        json!({ "machine": "ai-vm", "image": "Ubuntu Base" }),
    )
    .await;
    assert!(wrong_kind.is_error);

    // 3. attach_media resolves ISO by name, posts image_id + target_dev, polls UpdateMedia job,
    //    and returns refreshed machine with attached_media.
    let res = call_tool(
        &transport,
        &cfg,
        "attach_media",
        json!({
            "machine": "ai-vm",
            "image": "Alpine 3.21",
            "target_dev": "sda",
            "wait": true
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let attach_req = captured_attach.lock().unwrap().take().unwrap();
    assert_eq!(attach_req["image_id"], iso_id.to_string());
    assert_eq!(attach_req["target_dev"], "sda");
    let ContentBlock::Text { text } = &res.content[0] else {
        panic!("expected text content block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["job"]["kind"], "update_media");
    assert_eq!(parsed["job"]["state"], "succeeded");
    assert_eq!(parsed["machine"]["attached_media"][0]["target_dev"], "sda");

    // 4. eject_media sends optional target_dev and returns updated Machine.
    let res = call_tool(
        &transport,
        &cfg,
        "eject_media",
        json!({
            "machine": "ai-vm",
            "target_dev": "sda"
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let eject_req = captured_eject.lock().unwrap().take().unwrap();
    assert_eq!(eject_req["target_dev"], "sda");
    let ContentBlock::Text { text } = &res.content[0] else {
        panic!("expected text content block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["id"], mid.to_string());
}

#[tokio::test]
async fn metrics_and_move_machine_enforce_scopes_prefix_and_job_polling() {
    let mid = Uuid::new_v4();
    let other_mid = Uuid::new_v4();
    let move_job_id = Uuid::new_v4();
    let machine_in_prefix = sample_machine(mid, "ai-vm");
    let machine_out_prefix = sample_machine(other_mid, "prod-vm");
    let mut moved_machine = sample_machine(mid, "ai-vm");
    moved_machine.node_id = "kvm-2".into();
    moved_machine.node_name = "KVM 2".into();

    let captured_move: std::sync::Arc<Mutex<Option<Value>>> = std::sync::Arc::new(Mutex::new(None));
    let captured_move_clone = std::sync::Arc::clone(&captured_move);

    let m_in_clone = machine_in_prefix.clone();
    let m_out_clone = machine_out_prefix.clone();
    let moved_clone = moved_machine.clone();
    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path.starts_with("/api/machines?") {
                return Ok(
                    serde_json::to_value(vec![m_in_clone.clone(), m_out_clone.clone()]).unwrap(),
                );
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{mid}") {
                return Ok(serde_json::to_value(&moved_clone).unwrap());
            }
            if method == HttpMethod::Get && path == "/api/nodes/kvm-1/metrics?limit=60" {
                return Ok(json!({
                    "node_id": "kvm-1",
                    "points": [{
                        "ts": "2026-01-01T00:00:00Z",
                        "cpu_usage_pct": 24.5,
                        "load_avg_1m": 1.2,
                        "memory_used_mib": 8192,
                        "memory_total_mib": 32768,
                        "disk_used_gib": 120,
                        "disk_total_gib": 500,
                        "running_vms": 2,
                        "ws_rtt_ms": 4
                    }]
                }));
            }
            if method == HttpMethod::Get && path == format!("/api/machines/{mid}/metrics?limit=30")
            {
                return Ok(json!({
                    "machine_id": mid,
                    "points": [{
                        "ts": "2026-01-01T00:00:00Z",
                        "cpu_pct": 12.5,
                        "memory_used_mib": 1024,
                        "memory_total_mib": 4096,
                        "disk_used_bytes": 5_368_709_120_u64
                    }]
                }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/move") {
                *captured_move_clone.lock().unwrap() = body.cloned();
                return Ok(json!({
                    "id": move_job_id,
                    "kind": "restore_machine",
                    "state": "succeeded",
                    "machine_id": mid,
                    "user_id": Uuid::nil(),
                    "message": "Moved to kvm-2",
                    "progress": 1.0,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:10Z"
                }));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{move_job_id}") {
                return Ok(json!({
                    "id": move_job_id,
                    "kind": "restore_machine",
                    "state": "succeeded",
                    "machine_id": mid,
                    "user_id": Uuid::nil(),
                    "message": "Moved to kvm-2",
                    "progress": 1.0,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:10Z"
                }));
            }
            if method == HttpMethod::Get
                && path.starts_with(&format!("/api/jobs/{move_job_id}/log"))
            {
                return Ok(json!([
                    { "at": "2026-01-01T00:00:05Z", "message": "Restored on kvm-2" }
                ]));
            }
            panic!("unexpected call: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let ro_cfg = McpConfig::new(Some("ai-".into()))
        .unwrap()
        .with_allowed_scopes(vec![TokenScope::Read]);
    let vm_cfg = McpConfig::new(Some("ai-".into()))
        .unwrap()
        .with_allowed_scopes(vec![TokenScope::Read, TokenScope::Vm]);

    // 1. Read-only token can call get_node_metrics & get_machine_metrics, but NOT move_machine.
    let node_res = call_tool(
        &transport,
        &ro_cfg,
        "get_node_metrics",
        json!({ "node_id": "kvm-1", "limit": 60 }),
    )
    .await;
    assert!(!node_res.is_error, "{node_res:?}");
    let ContentBlock::Text { text } = &node_res.content[0] else {
        panic!("expected text block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["node_id"], "kvm-1");
    assert_eq!(parsed["points"][0]["ws_rtt_ms"], 4);

    let mach_res = call_tool(
        &transport,
        &ro_cfg,
        "get_machine_metrics",
        json!({ "machine": "ai-vm", "limit": 30 }),
    )
    .await;
    assert!(!mach_res.is_error, "{mach_res:?}");
    let ContentBlock::Text { text } = &mach_res.content[0] else {
        panic!("expected text block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["machine_id"], mid.to_string());
    assert_eq!(parsed["points"][0]["disk_used_bytes"], 5_368_709_120_u64);

    // 2. Prefix isolation blocks out-of-prefix machine for get_machine_metrics and move_machine.
    let refused_metrics = call_tool(
        &transport,
        &ro_cfg,
        "get_machine_metrics",
        json!({ "machine": "prod-vm" }),
    )
    .await;
    assert!(refused_metrics.is_error);
    let refused_move = call_tool(
        &transport,
        &vm_cfg,
        "move_machine",
        json!({ "machine": "prod-vm", "target_node_id": "kvm-2" }),
    )
    .await;
    assert!(refused_move.is_error);

    // 3. Scope check blocks move_machine under Read-only token.
    let denied_move = call_tool(
        &transport,
        &ro_cfg,
        "move_machine",
        json!({ "machine": "ai-vm", "target_node_id": "kvm-2" }),
    )
    .await;
    assert!(denied_move.is_error);

    // 4. Out-of-range limit and empty target_node_id fail locally.
    assert!(
        call_tool(
            &transport,
            &ro_cfg,
            "get_node_metrics",
            json!({ "node_id": "kvm-1", "limit": 0 }),
        )
        .await
        .is_error
    );
    assert!(
        call_tool(
            &transport,
            &vm_cfg,
            "move_machine",
            json!({ "machine": "ai-vm", "target_node_id": "   " }),
        )
        .await
        .is_error
    );

    // 5. move_machine posts MoveMachineRequest, polls job, and returns refreshed machine + logs.
    let move_res = call_tool(
        &transport,
        &vm_cfg,
        "move_machine",
        json!({
            "machine": "ai-vm",
            "target_node_id": "kvm-2",
            "keep_running": true,
            "wait": true
        }),
    )
    .await;
    assert!(!move_res.is_error, "{move_res:?}");
    let body = captured_move.lock().unwrap().take().unwrap();
    assert_eq!(body["target_node_id"], "kvm-2");
    assert_eq!(body["keep_running"], true);
    let ContentBlock::Text { text } = &move_res.content[0] else {
        panic!("expected text block");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["job"]["state"], "succeeded");
    assert_eq!(parsed["machine"]["node_id"], "kvm-2");
    assert_eq!(parsed["logs"][0]["message"], "Restored on kvm-2");
}

#[tokio::test]
async fn list_nodes_and_get_job_expose_read_only_node_update_fields() {
    let job_id = Uuid::new_v4();
    let transport = MockTransport::new(
        Box::new(move |method, path, _| {
            if method == HttpMethod::Get && path == "/api/nodes" {
                return Ok(json!([{
                    "id": "kvm-1",
                    "name": "KVM 1",
                    "provider": "libvirt",
                    "arch": "x86_64",
                    "supported_os": ["linux", "windows"],
                    "status": "online",
                    "draining": true,
                    "schedulable": true,
                    "memory_reserve_mib": 4096,
                    "labels": [],
                    "capabilities": { "remote_update": true },
                    "version": "0.3.2",
                    "version_status": "update_available",
                    "last_seen_at": "2026-01-01T00:00:00Z",
                    "update_policy": "auto",
                    "target_triple": "x86_64-unknown-linux-gnu",
                    "update_state": "staging",
                    "target_version": "0.4.0",
                    "active_update_job_id": job_id
                }]));
            }
            if method == HttpMethod::Get && path == format!("/api/jobs/{job_id}") {
                return Ok(json!({
                    "id": job_id,
                    "kind": "update_node",
                    "state": "running",
                    "machine_id": null,
                    "message": "Downloading lab-node v0.4.0",
                    "progress": 0.4,
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:01Z"
                }));
            }
            panic!("unexpected request: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let ro_cfg = McpConfig::default().with_allowed_scopes(vec![TokenScope::Read]);

    let nodes_res = call_tool(&transport, &ro_cfg, "list_nodes", json!({})).await;
    assert!(!nodes_res.is_error, "{nodes_res:?}");
    let ContentBlock::Text { text } = &nodes_res.content[0] else {
        panic!("expected text block");
    };
    let parsed_nodes: Value = serde_json::from_str(text).unwrap();
    let node = &parsed_nodes["nodes"][0];
    assert_eq!(node["capabilities"]["remote_update"], true);
    assert_eq!(node["update_policy"], "auto");
    assert_eq!(node["target_triple"], "x86_64-unknown-linux-gnu");
    assert_eq!(node["update_state"], "staging");
    assert_eq!(node["target_version"], "0.4.0");
    assert_eq!(node["active_update_job_id"], job_id.to_string());

    let job_res = call_tool(
        &transport,
        &ro_cfg,
        "get_job",
        json!({ "job_id": job_id.to_string() }),
    )
    .await;
    assert!(!job_res.is_error, "{job_res:?}");
    let ContentBlock::Text { text } = &job_res.content[0] else {
        panic!("expected text block");
    };
    let parsed_job: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed_job["kind"], "update_node");
    assert!(parsed_job.get("user_id").is_none());
}

#[tokio::test]
async fn create_list_and_move_support_labels_tags_groups_visibility_and_isolated_override() {
    use std::sync::{Arc, Mutex};

    // Schema assertions for all newly added parameters.
    let defs = crate::schema::tool_definitions();
    let find_props = |name: &str| {
        defs.iter().find(|d| d.name == name).unwrap().input_schema["properties"]
            .as_object()
            .unwrap()
            .clone()
    };
    for name in ["create_machine", "create_machines"] {
        let p = find_props(name);
        for field in ["node_labels", "tags", "group_id", "visibility"] {
            assert!(p.contains_key(field), "{name} schema missing {field}");
        }
    }
    let list_p = find_props("list_machines");
    assert!(list_p.contains_key("group_id"));
    assert!(list_p.contains_key("tag"));
    assert!(find_props("move_machine").contains_key("force_break_isolated"));

    let gid = Uuid::new_v4();
    let mid = Uuid::new_v4();
    let jid = Uuid::new_v4();
    let mut m1 = sample_machine(mid, "qa-box");
    m1.group_id = Some(gid);
    m1.tags = vec!["qa".into(), "env-staging".into()];
    let m2 = sample_machine(Uuid::new_v4(), "other-box");

    let captured_create: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_batch: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_move: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_list_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let c_create = Arc::clone(&captured_create);
    let c_batch = Arc::clone(&captured_batch);
    let c_move = Arc::clone(&captured_move);
    let c_paths = Arc::clone(&captured_list_paths);
    let m1_for_create = m1.clone();
    let m_list = vec![m1, m2];

    let catalog = json!({
        "os": [{
            "id": "ubuntu-24.04-server",
            "os": "linux",
            "name": "Ubuntu 24.04 Server",
            "description": "",
            "available": true,
            "minutes": 2,
            "min": { "vcpus": 1, "memory_mib": 1024, "disk_gib": 16 }
        }],
        "presets": [{
            "id": "small",
            "os": "linux",
            "vcpus": 2,
            "memory_mib": 2048,
            "disk_gib": 20
        }],
        "media": []
    });

    let transport = MockTransport::new(
        Box::new(move |method, path, body| {
            if method == HttpMethod::Get && path == "/api/catalog" {
                return Ok(catalog.clone());
            }
            if method == HttpMethod::Get && path.starts_with("/api/machines") {
                c_paths.lock().unwrap().push(path.to_owned());
                return Ok(serde_json::to_value(&m_list).unwrap());
            }
            if method == HttpMethod::Post && path == "/api/machines" {
                *c_create.lock().unwrap() = body.cloned();
                return Ok(json!({
                    "machine": m1_for_create,
                    "job": {
                        "id": jid,
                        "kind": "create_machine",
                        "state": "queued",
                        "machine_id": mid,
                        "message": "Queued",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    }
                }));
            }
            if method == HttpMethod::Post && path == "/api/machines/batch" {
                *c_batch.lock().unwrap() = body.cloned();
                return Ok(json!({
                    "machines": [{
                        "machine": m1_for_create,
                        "job": {
                            "id": jid,
                            "kind": "create_machine",
                            "state": "queued",
                            "machine_id": mid,
                            "message": "Queued",
                            "created_at": "2026-01-01T00:00:00Z",
                            "updated_at": "2026-01-01T00:00:00Z"
                        }
                    }]
                }));
            }
            if method == HttpMethod::Post && path == format!("/api/machines/{mid}/move") {
                *c_move.lock().unwrap() = body.cloned();
                return Ok(json!({
                    "id": jid,
                    "kind": "restore_machine",
                    "state": "queued",
                    "machine_id": mid,
                    "message": "Moving",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }));
            }
            panic!("unexpected request: {method:?} {path}");
        }),
        Box::new(|_| unreachable!()),
    );

    let cfg = McpConfig::default();

    // 1. create_machine with node_labels, tags, group_id, visibility
    let res = call_tool(
        &transport,
        &cfg,
        "create_machine",
        json!({
            "name": "qa-box",
            "os_variant": "ubuntu-24.04-server",
            "node_labels": ["gpu", "region=us-east"],
            "tags": ["QA", "env-staging"],
            "group_id": gid.to_string(),
            "visibility": "group",
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let req = captured_create.lock().unwrap().take().unwrap();
    assert_eq!(req["node_labels"], json!(["gpu", "region=us-east"]));
    assert_eq!(req["tags"], json!(["qa", "env-staging"]));
    assert_eq!(req["group_id"], gid.to_string());
    assert_eq!(req["visibility"], "group");

    // 2. create_machines forwards the same fields
    let res = call_tool(
        &transport,
        &cfg,
        "create_machines",
        json!({
            "name": "qa-batch",
            "count": 2,
            "os_variant": "ubuntu-24.04-server",
            "node_labels": ["nvme"],
            "tags": ["batch"],
            "visibility": "private",
            "wait": false
        }),
    )
    .await;
    assert!(!res.is_error, "{res:?}");
    let breq = captured_batch.lock().unwrap().take().unwrap();
    assert_eq!(breq["machine"]["node_labels"], json!(["nvme"]));
    assert_eq!(breq["machine"]["tags"], json!(["batch"]));
    assert_eq!(breq["machine"]["visibility"], "private");

    // 3. list_machines filters by group_id and tag (passing query params & filtering results)
    let list_res = call_tool(
        &transport,
        &cfg,
        "list_machines",
        json!({ "group_id": gid.to_string(), "tag": "ENV-STAGING" }),
    )
    .await;
    assert!(!list_res.is_error, "{list_res:?}");
    let ContentBlock::Text { text } = &list_res.content[0] else {
        panic!("expected text");
    };
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["count"], 1);
    assert_eq!(parsed["machines"][0]["name"], "qa-box");
    let list_path = captured_list_paths.lock().unwrap().last().unwrap().clone();
    assert!(
        list_path.contains(&format!("group_id={gid}")),
        "{list_path}"
    );
    assert!(list_path.contains("tag=ENV-STAGING"), "{list_path}");

    // 4. move_machine passes force_break_isolated
    let move_res = call_tool(
        &transport,
        &cfg,
        "move_machine",
        json!({
            "machine": "qa-box",
            "target_node_id": "kvm-02",
            "keep_running": true,
            "force_break_isolated": true,
            "wait": false
        }),
    )
    .await;
    assert!(!move_res.is_error, "{move_res:?}");
    let mreq = captured_move.lock().unwrap().take().unwrap();
    assert_eq!(mreq["target_node_id"], "kvm-02");
    assert_eq!(mreq["keep_running"], true);
    assert_eq!(mreq["force_break_isolated"], true);
}
