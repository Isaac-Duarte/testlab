//! Discovery and job inspection MCP tool handlers.

use std::future::Future;
use std::time::Duration;

use lab_core::{Job, JobState, MachineState};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::{PollJobOutcome, poll_job_outcome_with_clock};
use super::{
    DEFAULT_WAIT_SECS, EmptyArgs, JobIdArgs, MachineOnlyArgs, ToolErr, ToolResult, default_true,
    parse_args, parse_uuid, prefixed_target_refused, resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::error::ClientError;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const RECENT_MACHINE_JOBS_LIMIT: usize = 20;
const MAX_METRICS_LIMIT: u32 = 360;

pub(super) async fn list_nodes<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> ToolResult {
    let _: EmptyArgs = parse_args(args)?;
    let nodes = client.nodes().await?;
    Ok(CallToolResult::json(
        &json!({ "count": nodes.len(), "nodes": nodes }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetNodeMetricsArgs {
    node_id: String,
    limit: Option<u32>,
}

pub(super) async fn get_node_metrics<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> ToolResult {
    let args: GetNodeMetricsArgs = parse_args(args)?;
    let node_id = args.node_id.trim();
    if node_id.is_empty() {
        return Err(ToolErr::msg("node_id must not be empty."));
    }
    if let Some(n) = args.limit
        && !(1..=MAX_METRICS_LIMIT).contains(&n)
    {
        return Err(ToolErr::msg(format!(
            "limit must be between 1 and {MAX_METRICS_LIMIT} (got {n})."
        )));
    }
    Ok(CallToolResult::json(
        &client.node_metrics(node_id, args.limit).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMachinesArgs {
    state: Option<MachineState>,
    node_id: Option<String>,
    group_id: Option<Uuid>,
    tag: Option<String>,
    #[serde(default)]
    mine_only: bool,
    #[serde(default = "default_true")]
    in_prefix_only: bool,
}

pub(super) async fn list_machines<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: ListMachinesArgs = parse_args(args)?;
    let node_id = args
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag = args.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut machines = client
        .machines_query(true, node_id, args.group_id, tag)
        .await?;
    if args.mine_only {
        let me = client.me().await?;
        machines.retain(|m| m.owner_id == me.id);
    }
    machines.retain(|m| !m.imported);
    if let Some(prefix) = config.prefix()
        && (args.in_prefix_only || config.enforce_prefix_on_list())
    {
        machines.retain(|m| m.name.starts_with(prefix));
    }
    if let Some(state) = args.state {
        machines.retain(|m| m.state == state);
    }
    if let Some(node_id) = node_id {
        machines.retain(|m| m.node_id == node_id);
    }
    if let Some(group_id) = args.group_id {
        machines.retain(|m| m.group_id == Some(group_id));
    }
    if let Some(tag) = tag {
        machines.retain(|m| m.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)));
    }
    Ok(CallToolResult::json(&json!({
        "prefix": config.prefix(),
        "count": machines.len(),
        "machines": machines,
    })))
}

pub(super) async fn get_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let machine = client.machine(m.id).await?;
    let snapshots = client.snapshots(m.id).await?;
    let mut jobs = client.jobs(Some(m.id)).await?;
    jobs.truncate(RECENT_MACHINE_JOBS_LIMIT);
    Ok(CallToolResult::json(&json!({
        "machine": machine,
        "snapshots": snapshots,
        "recent_jobs": jobs,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMachineMetricsArgs {
    machine: String,
    limit: Option<u32>,
}

pub(super) async fn get_machine_metrics<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GetMachineMetricsArgs = parse_args(args)?;
    if let Some(n) = args.limit
        && !(1..=MAX_METRICS_LIMIT).contains(&n)
    {
        return Err(ToolErr::msg(format!(
            "limit must be between 1 and {MAX_METRICS_LIMIT} (got {n})."
        )));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(
        &client.machine_metrics(m.id, args.limit).await?,
    ))
}

pub(super) async fn list_recordings<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let recordings = client.recordings(m.id).await?;
    Ok(CallToolResult::json(&json!({
        "machine_id": m.id,
        "machine_name": m.name,
        "count": recordings.len(),
        "recordings": recordings,
    })))
}

/// Verify that `job_id` is accessible under the active MCP safety guardrails (`--prefix` and
/// non-imported machine isolation) and return the fetched [`Job`].
async fn enforce_job_access<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    job_id: Uuid,
) -> Result<Job, ToolErr> {
    let job = client.job(job_id).await?;
    match job.machine_id {
        Some(mid) => match client.machine(mid).await {
            Ok(m) => {
                if let Some(prefix) = config.prefix()
                    && !m.name.starts_with(prefix)
                {
                    return Err(prefixed_target_refused(&mid.to_string(), prefix));
                }
                if m.imported {
                    return Err(ToolErr::msg(format!(
                        "Refused: '{}' ({}) is an imported machine and cannot be targeted through MCP.",
                        m.name, m.id
                    )));
                }
            }
            Err(ClientError::Api { status: 404, .. }) => {
                if let Some(prefix) = config.prefix()
                    && !job
                        .machine_name
                        .as_deref()
                        .is_some_and(|n| n.starts_with(prefix))
                {
                    return Err(prefixed_target_refused(&mid.to_string(), prefix));
                }
                match job.machine_imported {
                    Some(false) => {}
                    Some(true) => {
                        return Err(ToolErr::msg(format!(
                            "Refused: job '{job_id}' belongs to an imported machine and cannot be targeted through MCP."
                        )));
                    }
                    None => {
                        return Err(ToolErr::msg(format!(
                            "Refused: machine '{mid}' for job '{job_id}' no longer exists and its isolation metadata is unavailable."
                        )));
                    }
                }
            }
            Err(e) => return Err(e.into()),
        },
        None => {
            if let Some(prefix) = config.prefix() {
                return Err(ToolErr::msg(format!(
                    "Refused: job '{job_id}' is not associated with a '{prefix}*' machine."
                )));
            }
        }
    }
    Ok(job)
}

pub(super) async fn get_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: JobIdArgs = parse_args(args)?;
    let id = parse_uuid(&args.job_id, "job_id")?;
    Ok(CallToolResult::json(
        &enforce_job_access(client, config, id).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobLogsArgs {
    job_id: String,
    tail: Option<u32>,
}

pub(super) async fn get_job_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GetJobLogsArgs = parse_args(args)?;
    let id = parse_uuid(&args.job_id, "job_id")?;
    if let Some(n) = args.tail
        && !(1..=1000).contains(&n)
    {
        return Err(ToolErr::msg(format!(
            "tail must be between 1 and 1000 (got {n})."
        )));
    }
    enforce_job_access(client, config, id).await?;
    let logs = client.job_log(id, args.tail).await?;
    Ok(CallToolResult::json(&json!({ "job_id": id, "logs": logs })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitForJobArgs {
    job_id: String,
    timeout_secs: Option<u64>,
}

pub(super) async fn wait_for_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    wait_for_job_with_clock(
        client,
        config,
        args,
        progress,
        tokio::time::Instant::now,
        tokio::time::sleep,
    )
    .await
    .unwrap_or_else(|e| e.0)
}

async fn wait_for_job_with_clock<T, N, S, SFut>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
    now_fn: N,
    sleep_fn: S,
) -> ToolResult
where
    T: ApiTransport + ?Sized,
    N: FnMut() -> tokio::time::Instant,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let args: WaitForJobArgs = parse_args(args)?;
    let id = parse_uuid(&args.job_id, "job_id")?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    enforce_job_access(client, config, id).await?;
    match poll_job_outcome_with_clock(client, id, timeout, progress, now_fn, sleep_fn).await? {
        PollJobOutcome::Finished(job, logs) => {
            let failed = job.state == JobState::Failed;
            Ok(CallToolResult::json_with_error(
                &json!({ "job": job, "logs": logs }),
                failed,
            ))
        }
        PollJobOutcome::TimedOut {
            job,
            logs,
            waited_secs,
        } => Ok(CallToolResult::json(&json!({
            "job": job,
            "logs": logs,
            "timed_out": true,
            "waited_secs": waited_secs,
            "hint": "Job is still running; call wait_for_job again with a suitable timeout_secs to continue waiting, or cancel_job to stop it.",
        }))),
    }
}

pub(super) async fn cancel_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: JobIdArgs = parse_args(args)?;
    let id = parse_uuid(&args.job_id, "job_id")?;
    enforce_job_access(client, config, id).await?;
    Ok(CallToolResult::json(&client.cancel_job(id).await?))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{get_job, get_job_logs, get_machine, wait_for_job, wait_for_job_with_clock};
    use crate::McpConfig;
    use crate::error::{ClientError, ClientResult};
    use crate::protocol::{CallToolResult, ContentBlock};
    use crate::schema::tool_definitions;
    use crate::transport::{ApiClient, ApiTransport, HttpMethod};

    fn extract_text(res: &CallToolResult) -> &str {
        match &res.content[0] {
            ContentBlock::Text { text } => text,
            ContentBlock::Image { .. } => panic!("expected text content block"),
        }
    }

    fn parse_result_json(res: &CallToolResult) -> Value {
        serde_json::from_str(extract_text(res)).expect("result text must be valid JSON")
    }

    struct StubTransport {
        job_payload: Value,
        log_payload: Value,
        machine_404: bool,
        empty_machines: bool,
    }

    #[async_trait::async_trait]
    impl ApiTransport for StubTransport {
        async fn request_json(
            &self,
            method: HttpMethod,
            path: &str,
            _body: Option<Value>,
            _timeout: Option<Duration>,
        ) -> ClientResult<Value> {
            assert_eq!(method, HttpMethod::Get);
            if self.empty_machines && path.starts_with("/api/machines") {
                return Ok(json!([]));
            }
            if self.machine_404 && path.starts_with("/api/machines/") {
                return Err(ClientError::Api {
                    status: 404,
                    error: lab_core::ApiError {
                        code: "not_found".into(),
                        message: "That machine was not found".into(),
                        hint: None,
                        field: None,
                    },
                });
            }
            if path.contains("/log") {
                Ok(self.log_payload.clone())
            } else {
                Ok(self.job_payload.clone())
            }
        }

        async fn get_bytes(
            &self,
            _path: &str,
            _timeout: Option<Duration>,
        ) -> ClientResult<Vec<u8>> {
            unreachable!()
        }
    }

    fn job_json(id: Uuid, state: &str) -> Value {
        json!({
            "id": id,
            "kind": "create_machine",
            "state": state,
            "machine_id": null,
            "user_id": Uuid::nil(),
            "message": "Installing packages",
            "progress": 0.4,
            "eta_seconds": 180,
            "step_label": "Install OS",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:05Z"
        })
    }

    async fn run_timed_wait(
        transport: &StubTransport,
        cfg: &McpConfig,
        args: Value,
    ) -> (CallToolResult, Duration) {
        let client = ApiClient::new(transport);
        let base = tokio::time::Instant::now();
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let (e_now, e_sleep) = (Arc::clone(&elapsed), Arc::clone(&elapsed));
        let res = wait_for_job_with_clock(
            &client,
            cfg,
            args,
            None,
            move || base + *e_now.lock().unwrap(),
            move |d| {
                *e_sleep.lock().unwrap() += d;
                std::future::ready(())
            },
        )
        .await
        .unwrap_or_else(|e| e.0);
        let dur = *elapsed.lock().unwrap();
        (res, dur)
    }

    #[test]
    fn wait_for_job_schema_describes_timeout_secs_without_wait_true_copy() {
        let defs = tool_definitions();
        let def = defs.iter().find(|t| t.name == "wait_for_job").unwrap();
        assert!(def.description.contains("timeout_secs"));
        assert!(def.description.contains("timed_out"));
        assert_eq!(def.input_schema["required"], json!(["job_id"]));
        let prop = &def.input_schema["properties"]["timeout_secs"];
        assert_eq!(prop["type"], json!("integer"));
        assert_eq!(prop["minimum"], json!(1));
        assert_eq!(prop["maximum"], json!(3600));
        assert_eq!(prop["default"], json!(600));
        assert!(!prop["description"].as_str().unwrap().contains("wait=true"));
    }

    #[tokio::test]
    async fn wait_for_job_timeout_validation_custom_timeout_and_clamping() {
        let id = Uuid::new_v4();
        let transport = StubTransport {
            job_payload: job_json(id, "running"),
            log_payload: json!([{ "at": "2026-01-01T00:00:02Z", "message": "Copying files" }]),
            machine_404: false,
            empty_machines: false,
        };
        let client = ApiClient::new(&transport);
        let cfg = McpConfig::default();

        for bad in [0_u64, 3601_u64] {
            let res = wait_for_job(
                &client,
                &cfg,
                json!({ "job_id": id.to_string(), "timeout_secs": bad }),
                None,
            )
            .await;
            assert!(res.is_error);
            assert!(extract_text(&res).contains("timeout_secs must be between 1 and 3600"));
        }

        let (res, dur) = run_timed_wait(
            &transport,
            &cfg,
            json!({ "job_id": id.to_string(), "timeout_secs": 30 }),
        )
        .await;
        assert!(!res.is_error, "{res:?}");
        assert_eq!(dur, Duration::from_secs(30));
        let payload = parse_result_json(&res);
        assert_eq!(payload["timed_out"], json!(true));
        assert_eq!(payload["waited_secs"], json!(30));
        assert_eq!(payload["job"]["step_label"], json!("Install OS"));
        assert_eq!(payload["job"]["eta_seconds"], json!(180));
        assert_eq!(payload["logs"][0]["message"], json!("Copying files"));
        let hint = payload["hint"].as_str().unwrap();
        assert!(hint.contains("wait_for_job") && hint.contains("cancel_job"));

        let clamped_cfg = McpConfig::default().with_max_sync_wait_secs(45);
        let (res, dur) = run_timed_wait(
            &transport,
            &clamped_cfg,
            json!({ "job_id": id.to_string(), "timeout_secs": 300 }),
        )
        .await;
        assert!(!res.is_error, "{res:?}");
        assert_eq!(dur, Duration::from_secs(45));
        assert_eq!(parse_result_json(&res)["waited_secs"], json!(45));
    }

    #[tokio::test]
    async fn wait_for_job_terminal_states_and_not_found_hint() {
        for (state, expect_error) in [("succeeded", false), ("cancelled", false), ("failed", true)]
        {
            let id = Uuid::new_v4();
            let transport = StubTransport {
                job_payload: job_json(id, state),
                log_payload: json!([{ "at": "2026-01-01T00:00:02Z", "message": format!("ended {state}") }]),
                machine_404: false,
                empty_machines: false,
            };
            let client = ApiClient::new(&transport);
            let res = wait_for_job(
                &client,
                &McpConfig::default(),
                json!({ "job_id": id.to_string() }),
                None,
            )
            .await;
            assert_eq!(res.is_error, expect_error);
            let body = parse_result_json(&res);
            assert_eq!(body["job"]["state"], json!(state));
            assert_eq!(body["logs"][0]["message"], json!(format!("ended {state}")));
        }

        let empty = StubTransport {
            job_payload: Value::Null,
            log_payload: json!([]),
            machine_404: false,
            empty_machines: true,
        };
        let res = get_machine(
            &ApiClient::new(&empty),
            &McpConfig::default(),
            json!({ "machine": "nonexistent-vm" }),
        )
        .await
        .unwrap_or_else(|e| e.0);
        assert!(res.is_error);
        let text = extract_text(&res);
        assert!(text.contains("list_machines") && !text.contains("labctl"));
    }

    #[tokio::test]
    async fn deleted_machine_job_access_uses_snapshot_metadata_and_fails_closed() {
        let make_job = |id: Uuid, mid: Uuid, name: Option<&str>, imported: Option<bool>| {
            let mut v = job_json(id, "succeeded");
            v["kind"] = json!("delete_machine");
            v["machine_id"] = json!(mid);
            if let Some(n) = name {
                v["machine_name"] = json!(n);
            }
            if let Some(imp) = imported {
                v["machine_imported"] = json!(imp);
            }
            v
        };
        let prefixed = McpConfig::new(Some("ifd-".into())).unwrap();
        let unprefixed = McpConfig::default();

        // 1. Deleted in-prefix non-imported machine succeeds for wait/get/logs.
        let (ok_id, ok_mid) = (Uuid::new_v4(), Uuid::new_v4());
        let ok_t = StubTransport {
            job_payload: make_job(ok_id, ok_mid, Some("ifd-box"), Some(false)),
            log_payload: json!([{ "at": "2026-01-01T00:00:05Z", "message": "Removed VM" }]),
            machine_404: true,
            empty_machines: false,
        };
        let ok_c = ApiClient::new(&ok_t);
        for cfg in [&prefixed, &unprefixed] {
            let w = wait_for_job(&ok_c, cfg, json!({ "job_id": ok_id.to_string() }), None).await;
            assert!(!w.is_error && parse_result_json(&w)["job"]["state"] == json!("succeeded"));
            let g = get_job(&ok_c, cfg, json!({ "job_id": ok_id.to_string() }))
                .await
                .unwrap_or_else(|e| e.0);
            assert!(!g.is_error && parse_result_json(&g)["machine_name"] == json!("ifd-box"));
            let l = get_job_logs(&ok_c, cfg, json!({ "job_id": ok_id.to_string() }))
                .await
                .unwrap_or_else(|e| e.0);
            assert!(!l.is_error);
        }

        // 2-4. Deleted out-of-prefix imported (anti-oracle), in-prefix imported, and missing metadata.
        for (name, imported, cfgs, must_contain, must_not_contain) in [
            (
                Some("prod-imp"),
                Some(true),
                vec![&prefixed],
                "--prefix 'ifd-'",
                &["imported", "prod-imp"][..],
            ),
            (
                Some("ifd-imp"),
                Some(true),
                vec![&prefixed, &unprefixed],
                "imported",
                &[][..],
            ),
            (
                Some("ifd-box"),
                None,
                vec![&prefixed, &unprefixed],
                "isolation metadata",
                &[][..],
            ),
        ] {
            let (jid, mid) = (Uuid::new_v4(), Uuid::new_v4());
            let t = StubTransport {
                job_payload: make_job(jid, mid, name, imported),
                log_payload: json!([]),
                machine_404: true,
                empty_machines: false,
            };
            let c = ApiClient::new(&t);
            for cfg in cfgs {
                let res = wait_for_job(&c, cfg, json!({ "job_id": jid.to_string() }), None).await;
                assert!(res.is_error);
                let text = extract_text(&res);
                assert!(text.contains(must_contain), "{text}");
                for forbidden in must_not_contain {
                    assert!(!text.contains(forbidden), "{text}");
                }
            }
        }
    }
}
