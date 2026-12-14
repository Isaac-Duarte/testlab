//! Stdio Model Context Protocol (MCP) server for AI-driven VM and software testing.
//!
//! Thin transport wrapper delegating all JSON-RPC 2.0 protocol handling, schema definitions,
//! and shared [`lab_mcp`] tool implementations over [`crate::client::Client`].

pub use lab_mcp::{McpConfig, protocol, schema, tools};

use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::client::Client;

/// Run the MCP server on the process's stdin and stdout until EOF.
pub async fn serve_stdio(client: Client, config: McpConfig) -> std::io::Result<()> {
    lab_mcp::serve_stdio(&client, config).await
}

/// Run the MCP server over caller-provided async line reader and writer streams.
///
/// Never writes anything other than newline-delimited JSON-RPC 2.0 responses to `writer`.
pub async fn serve<R, W>(
    client: Client,
    config: McpConfig,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    lab_mcp::serve(&client, config, reader, writer).await
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use lab_core::{
        CatalogResponse, JobKind, JobLogLine, JobState, ResizeMachineRequest, Resources,
    };
    use lab_mcp::handle_request;
    use lab_mcp::protocol::{CallToolResult, ContentBlock, JsonRpcRequest};
    use lab_mcp::schema::tool_definitions;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::client::tests::{MockServer, job as sample_job, machine as sample_machine};

    fn extract_text(res: &CallToolResult) -> &str {
        match &res.content[0] {
            ContentBlock::Text { text } => text,
            ContentBlock::Image { .. } => panic!("expected text content block"),
        }
    }

    async fn call_tool(
        client: &Client,
        config: &McpConfig,
        name: &str,
        arguments: Value,
    ) -> CallToolResult {
        let req = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({ "name": name, "arguments": arguments })),
        };
        let resp = handle_request(client, config, req).await.unwrap();
        serde_json::from_value(resp.result.expect("expected result")).unwrap()
    }

    #[test]
    fn resize_machine_schema_declares_expected_fields() {
        let defs = tool_definitions();
        let schema = &defs
            .iter()
            .find(|t| t.name == "resize_machine")
            .expect("resize_machine registered")
            .input_schema;
        assert_eq!(
            (&schema["type"], &schema["required"]),
            (&json!("object"), &json!(["machine"]))
        );
        let props = schema["properties"].as_object().unwrap();
        for field in [
            "machine",
            "size",
            "vcpus",
            "memory_mib",
            "disk_gib",
            "restart",
            "wait",
            "timeout_secs",
        ] {
            assert!(props.contains_key(field), "missing property {field}");
        }
        assert_eq!(props["size"]["enum"], json!(["small", "medium", "large"]));
        assert_eq!(
            (&props["restart"]["default"], &props["wait"]["default"]),
            (&json!(false), &json!(true))
        );
    }

    #[tokio::test]
    async fn resize_machine_validates_args_and_enforces_prefix() {
        let client = Client::new("http://127.0.0.1:9").unwrap();
        let config = McpConfig::new(Some("e2e-".into())).unwrap();
        for (args, needle) in [
            (json!({ "machine": "e2e-box" }), "Specify at least one"),
            (json!({ "machine": "e2e-box", "size": "custom" }), "small"),
            (
                json!({ "machine": "personal-vm", "vcpus": 4 }),
                "outside the allowed --prefix 'e2e-'",
            ),
        ] {
            let res = call_tool(&client, &config, "resize_machine", args).await;
            assert!(res.is_error);
            assert!(extract_text(&res).contains(needle), "{res:?}");
        }
    }

    #[tokio::test]
    async fn resize_machine_preserves_grown_disk_polls_job_and_returns_machine() {
        let mut initial = sample_machine("e2e-box", "3f2a0000-0000-4000-8000-000000000001");
        initial.resources = Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 60,
        };
        let (machine_id, job_id) = (initial.id, Uuid::new_v4());
        let state_m = Arc::new(Mutex::new(initial));
        let captured: Arc<Mutex<Option<ResizeMachineRequest>>> = Arc::new(Mutex::new(None));
        let (m_list, m_get, m_resize, cap_resize) = (
            Arc::clone(&state_m),
            Arc::clone(&state_m),
            Arc::clone(&state_m),
            Arc::clone(&captured),
        );

        let srv = MockServer::start(
            Router::new()
                .route(
                    "/api/machines",
                    get(move || {
                        let l = vec![m_list.lock().unwrap().clone()];
                        async move { Json(l) }
                    }),
                )
                .route(
                    "/api/machines/{id}",
                    get(move |Path(id): Path<Uuid>| {
                        assert_eq!(id, machine_id);
                        let m = m_get.lock().unwrap().clone();
                        async move { Json(m) }
                    }),
                )
                .route(
                    "/api/catalog",
                    get(|| async {
                        Json(CatalogResponse {
                            os: vec![],
                            presets: vec![],
                            media: vec![],
                        })
                    }),
                )
                .route(
                    "/api/machines/{id}/resize",
                    post(
                        move |Path(id): Path<Uuid>, Json(req): Json<ResizeMachineRequest>| {
                            let (cap, m_arc) = (Arc::clone(&cap_resize), Arc::clone(&m_resize));
                            async move {
                                assert_eq!(id, machine_id);
                                {
                                    let mut m = m_arc.lock().unwrap();
                                    if let Some(v) = req.vcpus {
                                        m.resources.vcpus = v;
                                    }
                                    if let Some(mem) = req.memory_mib {
                                        m.resources.memory_mib = mem;
                                    }
                                    if let Some(d) = req.disk_gib {
                                        m.resources.disk_gib = d;
                                    }
                                }
                                *cap.lock().unwrap() = Some(req);
                                (
                                    StatusCode::ACCEPTED,
                                    Json(sample_job(
                                        job_id,
                                        JobKind::ResizeMachine,
                                        JobState::Queued,
                                        Some(id),
                                        "Resizing",
                                    )),
                                )
                            }
                        },
                    ),
                )
                .route(
                    "/api/jobs/{id}",
                    get(move |Path(id): Path<Uuid>| async move {
                        assert_eq!(id, job_id);
                        Json(sample_job(
                            id,
                            JobKind::ResizeMachine,
                            JobState::Succeeded,
                            Some(machine_id),
                            "Resized",
                        ))
                    }),
                )
                .route(
                    "/api/jobs/{id}/log",
                    get(|| async { Json(Vec::<JobLogLine>::new()) }),
                ),
        )
        .await;

        let client = Client::new(&srv.url).unwrap();
        let config = McpConfig::new(Some("e2e-".into())).unwrap();
        let res = call_tool(
            &client,
            &config,
            "resize_machine",
            json!({ "machine": "e2e-box", "size": "small", "vcpus": 3, "restart": true }),
        )
        .await;
        assert!(!res.is_error, "{res:?}");
        let body: Value = serde_json::from_str(extract_text(&res)).unwrap();
        assert_eq!(
            (&body["job"]["state"], &body["job"]["kind"]),
            (&json!("succeeded"), &json!("resize_machine"))
        );
        assert_eq!(
            (
                &body["machine"]["resources"]["vcpus"],
                &body["machine"]["resources"]["memory_mib"],
                &body["machine"]["resources"]["disk_gib"]
            ),
            (&json!(3), &json!(2048), &json!(60))
        );
        let seen = captured.lock().unwrap().take().unwrap();
        assert_eq!(
            (seen.vcpus, seen.memory_mib, seen.disk_gib, seen.restart),
            (Some(3), Some(2048), Some(60), true)
        );
    }
}
