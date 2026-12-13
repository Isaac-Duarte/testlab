//! Discovery and job inspection MCP tool handlers.

use std::future::Future;
use std::time::Duration;

use lab_core::{Job, JobState, MachineState};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::{PollJobOutcome, poll_job_outcome_with_clock};
use super::{
    DEFAULT_WAIT_SECS, EmptyArgs, MachineOnlyArgs, default_true, parse_args, parse_uuid,
    resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::error::ClientError;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const RECENT_MACHINE_JOBS_LIMIT: usize = 20;
const MAX_METRICS_LIMIT: u32 = 360;

pub(super) async fn host_capacity<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.capacity().await {
        Ok(cap) => CallToolResult::json(&cap),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_nodes<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.nodes().await {
        Ok(nodes) => CallToolResult::json(&json!({
            "count": nodes.len(),
            "nodes": nodes,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: GetNodeMetricsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let node_id = args.node_id.trim();
    if node_id.is_empty() {
        return CallToolResult::error("node_id must not be empty.");
    }
    if let Some(n) = args.limit
        && !(1..=MAX_METRICS_LIMIT).contains(&n)
    {
        return CallToolResult::error(format!(
            "limit must be between 1 and {MAX_METRICS_LIMIT} (got {n})."
        ));
    }
    match client.node_metrics(node_id, args.limit).await {
        Ok(history) => CallToolResult::json(&history),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_catalog<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.catalog().await {
        Ok(cat) => CallToolResult::json(&cat),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_images<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.images().await {
        Ok(imgs) => CallToolResult::json(&imgs),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: ListMachinesArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let node_id = args
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag = args.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut machines = match client
        .machines_query(true, node_id, args.group_id, tag)
        .await
    {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if args.mine_only {
        let me = match client.me().await {
            Ok(v) => v,
            Err(e) => return CallToolResult::from_client_error(&e),
        };
        machines.retain(|m| m.owner_id == me.id);
    }
    // Imported machines are never targetable through MCP, regardless of prefix settings.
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
    CallToolResult::json(&json!({
        "prefix": config.prefix(),
        "count": machines.len(),
        "machines": machines,
    }))
}

pub(super) async fn get_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let machine = match client.machine(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let snapshots = match client.snapshots(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let mut jobs = match client.jobs(Some(m.id)).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    jobs.truncate(RECENT_MACHINE_JOBS_LIMIT);
    CallToolResult::json(&json!({
        "machine": machine,
        "snapshots": snapshots,
        "recent_jobs": jobs,
    }))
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
) -> CallToolResult {
    let args: GetMachineMetricsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Some(n) = args.limit
        && !(1..=MAX_METRICS_LIMIT).contains(&n)
    {
        return CallToolResult::error(format!(
            "limit must be between 1 and {MAX_METRICS_LIMIT} (got {n})."
        ));
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.machine_metrics(m.id, args.limit).await {
        Ok(history) => CallToolResult::json(&history),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_recordings<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.recordings(m.id).await {
        Ok(recordings) => CallToolResult::json(&json!({
            "machine_id": m.id,
            "machine_name": m.name,
            "count": recordings.len(),
            "recordings": recordings,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

fn prefixed_target_refused(query: &str, prefix: &str) -> CallToolResult {
    CallToolResult::error(format!(
        "Refused or not found: target '{query}' was not found or is outside the allowed --prefix '{prefix}' \
         (this MCP server only operates on '{prefix}*' machines)."
    ))
}

/// Verify that `job_id` is accessible under the active MCP safety guardrails (`--prefix` and
/// non-imported machine isolation) and return the fetched [`Job`].
async fn enforce_job_access<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    job_id: Uuid,
) -> Result<Job, CallToolResult> {
    let job = client
        .job(job_id)
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    match job.machine_id {
        Some(mid) => match client.machine(mid).await {
            Ok(m) => {
                // Enforce prefix BEFORE imported check so out-of-prefix imported machines never
                // leak their real name or imported status.
                if let Some(prefix) = config.prefix()
                    && !m.name.starts_with(prefix)
                {
                    return Err(prefixed_target_refused(&mid.to_string(), prefix));
                }
                if m.imported {
                    return Err(CallToolResult::error(format!(
                        "Refused: '{}' ({}) is an imported machine and cannot be targeted through MCP.",
                        m.name, m.id
                    )));
                }
            }
            Err(ClientError::Api { status: 404, .. }) => {
                // Machine was deleted (e.g. completed `delete_machine` or cancelled create/clone).
                // Fall back to snapshotted job metadata, checking prefix BEFORE imported and
                // failing closed whenever isolation metadata is absent.
                if let Some(prefix) = config.prefix() {
                    let in_prefix = job
                        .machine_name
                        .as_deref()
                        .is_some_and(|n| n.starts_with(prefix));
                    if !in_prefix {
                        return Err(prefixed_target_refused(&mid.to_string(), prefix));
                    }
                }
                match job.machine_imported {
                    Some(false) => {}
                    Some(true) => {
                        return Err(CallToolResult::error(format!(
                            "Refused: job '{job_id}' belongs to an imported machine and cannot be targeted through MCP."
                        )));
                    }
                    None => {
                        return Err(CallToolResult::error(format!(
                            "Refused: machine '{mid}' for job '{job_id}' no longer exists and its isolation metadata is unavailable."
                        )));
                    }
                }
            }
            Err(e) => return Err(CallToolResult::from_client_error(&e)),
        },
        None => {
            if let Some(prefix) = config.prefix() {
                return Err(CallToolResult::error(format!(
                    "Refused: job '{job_id}' is not associated with a '{prefix}*' machine."
                )));
            }
        }
    }
    Ok(job)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobArgs {
    job_id: String,
}

pub(super) async fn get_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GetJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match enforce_job_access(client, config, id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(r) => r,
    }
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
) -> CallToolResult {
    let args: GetJobLogsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Some(n) = args.tail
        && !(1..=1000).contains(&n)
    {
        return CallToolResult::error(format!("tail must be between 1 and 1000 (got {n})."));
    }
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match client.job_log(id, args.tail).await {
        Ok(logs) => CallToolResult::json(&json!({ "job_id": id, "logs": logs })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
}

async fn wait_for_job_with_clock<T, N, S, SFut>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
    now_fn: N,
    sleep_fn: S,
) -> CallToolResult
where
    T: ApiTransport + ?Sized,
    N: FnMut() -> tokio::time::Instant,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let args: WaitForJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match poll_job_outcome_with_clock(client, id, timeout, progress, now_fn, sleep_fn).await {
        Ok(PollJobOutcome::Finished(job, logs)) => {
            // `wait_for_job` is an observation tool: `succeeded` and `cancelled` are valid
            // terminal outcomes (e.g. confirming a `cancel_job` call); only `failed` is an error.
            let failed = job.state == JobState::Failed;
            CallToolResult::json_with_error(&json!({ "job": job, "logs": logs }), failed)
        }
        Ok(PollJobOutcome::TimedOut {
            job,
            logs,
            waited_secs,
        }) => CallToolResult::json(&json!({
            "job": job,
            "logs": logs,
            "timed_out": true,
            "waited_secs": waited_secs,
            "hint": "Job is still running; call wait_for_job again with a suitable timeout_secs to continue waiting, or cancel_job to stop it.",
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelJobArgs {
    job_id: String,
}

pub(super) async fn cancel_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: CancelJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match client.cancel_job(id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::{wait_for_job, wait_for_job_with_clock};
    use crate::McpConfig;
    use crate::error::ClientResult;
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

    struct StubJobTransport {
        job_payload: Value,
        log_payload: Value,
    }

    #[async_trait::async_trait]
    impl ApiTransport for StubJobTransport {
        async fn request_json(
            &self,
            method: HttpMethod,
            path: &str,
            _body: Option<Value>,
            _timeout: Option<Duration>,
        ) -> ClientResult<Value> {
            assert_eq!(method, HttpMethod::Get);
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

    fn running_job_json(id: Uuid) -> Value {
        json!({
            "id": id,
            "kind": "create_machine",
            "state": "running",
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

    #[test]
    fn wait_for_job_schema_describes_timeout_secs_without_wait_true_copy() {
        let defs = tool_definitions();
        let def = defs
            .iter()
            .find(|t| t.name == "wait_for_job")
            .expect("wait_for_job must exist in schema");

        assert!(
            def.description.contains("timeout_secs"),
            "tool description should mention timeout_secs: {}",
            def.description
        );
        assert!(
            def.description.contains("timed_out"),
            "tool description should explain timeout return shape: {}",
            def.description
        );
        assert_eq!(def.input_schema["required"], json!(["job_id"]));
        let prop = &def.input_schema["properties"]["timeout_secs"];
        assert_eq!(prop["type"], json!("integer"));
        assert_eq!(prop["minimum"], json!(1));
        assert_eq!(prop["maximum"], json!(3600));
        assert_eq!(prop["default"], json!(600));
        let desc = prop["description"]
            .as_str()
            .expect("timeout_secs must have a description");
        assert!(
            !desc.contains("wait=true"),
            "wait_for_job has no wait param; description must not mention wait=true: {desc}"
        );
    }

    #[tokio::test]
    async fn wait_for_job_rejects_out_of_range_timeout_secs() {
        let id = Uuid::new_v4();
        let transport = StubJobTransport {
            job_payload: running_job_json(id),
            log_payload: json!([]),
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
            assert!(res.is_error, "timeout_secs={bad} must be rejected");
            let msg = extract_text(&res);
            assert!(
                msg.contains("timeout_secs must be between 1 and 3600"),
                "unexpected error for timeout_secs={bad}: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn wait_for_job_honors_custom_timeout_secs_and_returns_structured_timeout() {
        let id = Uuid::new_v4();
        let transport = StubJobTransport {
            job_payload: running_job_json(id),
            log_payload: json!([
                { "at": "2026-01-01T00:00:02Z", "message": "Copying files" }
            ]),
        };
        let client = ApiClient::new(&transport);
        let cfg = McpConfig::default();

        let base = tokio::time::Instant::now();
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let elapsed_now = Arc::clone(&elapsed);
        let elapsed_sleep = Arc::clone(&elapsed);

        let res = wait_for_job_with_clock(
            &client,
            &cfg,
            json!({ "job_id": id.to_string(), "timeout_secs": 30 }),
            None,
            move || base + *elapsed_now.lock().unwrap(),
            move |d| {
                *elapsed_sleep.lock().unwrap() += d;
                std::future::ready(())
            },
        )
        .await;

        assert!(
            !res.is_error,
            "wait_for_job timeout must return structured non-error payload: {res:?}"
        );
        assert_eq!(*elapsed.lock().unwrap(), Duration::from_secs(30));

        let payload = parse_result_json(&res);
        assert_eq!(payload["timed_out"], json!(true));
        assert_eq!(payload["waited_secs"], json!(30));
        assert_eq!(payload["job"]["state"], json!("running"));
        assert_eq!(payload["job"]["step_label"], json!("Install OS"));
        assert_eq!(payload["job"]["eta_seconds"], json!(180));
        assert_eq!(payload["logs"][0]["message"], json!("Copying files"));
        let hint = payload["hint"].as_str().expect("timeout payload has hint");
        assert!(hint.contains("wait_for_job"), "{hint}");
        assert!(hint.contains("timeout_secs"), "{hint}");
        assert!(hint.contains("cancel_job"), "{hint}");
    }

    #[tokio::test]
    async fn wait_for_job_clamps_timeout_secs_to_max_sync_wait_secs() {
        let id = Uuid::new_v4();
        let transport = StubJobTransport {
            job_payload: running_job_json(id),
            log_payload: json!([]),
        };
        let client = ApiClient::new(&transport);
        let cfg = McpConfig::default().with_max_sync_wait_secs(45);

        let base = tokio::time::Instant::now();
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let elapsed_now = Arc::clone(&elapsed);
        let elapsed_sleep = Arc::clone(&elapsed);

        let res = wait_for_job_with_clock(
            &client,
            &cfg,
            json!({ "job_id": id.to_string(), "timeout_secs": 300 }),
            None,
            move || base + *elapsed_now.lock().unwrap(),
            move |d| {
                *elapsed_sleep.lock().unwrap() += d;
                std::future::ready(())
            },
        )
        .await;

        assert!(!res.is_error, "{res:?}");
        assert_eq!(
            *elapsed.lock().unwrap(),
            Duration::from_secs(45),
            "timeout_secs must be clamped to max_sync_wait_secs"
        );
        let payload = parse_result_json(&res);
        assert_eq!(payload["timed_out"], json!(true));
        assert_eq!(payload["waited_secs"], json!(45));
    }

    #[tokio::test]
    async fn wait_for_job_treats_cancelled_as_structured_non_error_and_failed_as_error() {
        for (state, expect_error) in [("succeeded", false), ("cancelled", false), ("failed", true)]
        {
            let id = Uuid::new_v4();
            let mut payload = running_job_json(id);
            payload["state"] = json!(state);
            let transport = StubJobTransport {
                job_payload: payload,
                log_payload: json!([
                    { "at": "2026-01-01T00:00:02Z", "message": format!("ended {state}") }
                ]),
            };
            let client = ApiClient::new(&transport);
            let res = wait_for_job(
                &client,
                &McpConfig::default(),
                json!({ "job_id": id.to_string() }),
                None,
            )
            .await;
            assert_eq!(
                res.is_error, expect_error,
                "state={state} expected is_error={expect_error}, got {res:?}"
            );
            let body = parse_result_json(&res);
            assert_eq!(body["job"]["state"], json!(state));
            assert_eq!(body["logs"][0]["message"], json!(format!("ended {state}")));
        }
    }

    #[tokio::test]
    async fn get_machine_not_found_hint_mentions_list_machines_not_labctl() {
        struct EmptyMachinesTransport;

        #[async_trait::async_trait]
        impl ApiTransport for EmptyMachinesTransport {
            async fn request_json(
                &self,
                method: HttpMethod,
                path: &str,
                _body: Option<Value>,
                _timeout: Option<Duration>,
            ) -> ClientResult<Value> {
                assert_eq!(method, HttpMethod::Get);
                assert!(path.starts_with("/api/machines"), "unexpected path: {path}");
                Ok(json!([]))
            }

            async fn get_bytes(
                &self,
                _path: &str,
                _timeout: Option<Duration>,
            ) -> ClientResult<Vec<u8>> {
                unreachable!()
            }
        }

        let transport = EmptyMachinesTransport;
        let client = ApiClient::new(&transport);
        let res = super::get_machine(
            &client,
            &McpConfig::default(),
            json!({ "machine": "nonexistent-vm" }),
        )
        .await;
        assert!(res.is_error);
        let text = extract_text(&res);
        assert!(text.contains("list_machines"), "{text}");
        assert!(!text.contains("labctl"), "{text}");
    }

    #[tokio::test]
    async fn deleted_machine_job_access_uses_snapshot_metadata_and_fails_closed() {
        struct DeletedMachineJobTransport {
            job_payload: Value,
            log_payload: Value,
        }

        #[async_trait::async_trait]
        impl ApiTransport for DeletedMachineJobTransport {
            async fn request_json(
                &self,
                method: HttpMethod,
                path: &str,
                _body: Option<Value>,
                _timeout: Option<Duration>,
            ) -> ClientResult<Value> {
                assert_eq!(method, HttpMethod::Get);
                if path.starts_with("/api/machines/") {
                    return Err(crate::error::ClientError::Api {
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
                    return Ok(self.log_payload.clone());
                }
                Ok(self.job_payload.clone())
            }

            async fn get_bytes(
                &self,
                _path: &str,
                _timeout: Option<Duration>,
            ) -> ClientResult<Vec<u8>> {
                unreachable!()
            }
        }

        let make_deleted_job = |id: Uuid, mid: Uuid, name: Option<&str>, imported: Option<bool>| {
            let mut v = json!({
                "id": id,
                "kind": "delete_machine",
                "state": "succeeded",
                "machine_id": mid,
                "user_id": Uuid::nil(),
                "message": "Deleted",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:05Z"
            });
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

        // 1. Deleted in-prefix non-imported machine: wait_for_job, get_job, get_job_logs succeed.
        let ok_id = Uuid::new_v4();
        let ok_mid = Uuid::new_v4();
        let ok_transport = DeletedMachineJobTransport {
            job_payload: make_deleted_job(ok_id, ok_mid, Some("ifd-box"), Some(false)),
            log_payload: json!([{ "at": "2026-01-01T00:00:05Z", "message": "Removed VM" }]),
        };
        let ok_client = ApiClient::new(&ok_transport);
        for cfg in [&prefixed, &unprefixed] {
            let waited = wait_for_job(
                &ok_client,
                cfg,
                json!({ "job_id": ok_id.to_string() }),
                None,
            )
            .await;
            assert!(!waited.is_error, "{waited:?}");
            assert_eq!(
                parse_result_json(&waited)["job"]["state"],
                json!("succeeded")
            );

            let got = super::get_job(&ok_client, cfg, json!({ "job_id": ok_id.to_string() })).await;
            assert!(!got.is_error, "{got:?}");
            assert_eq!(parse_result_json(&got)["machine_name"], json!("ifd-box"));

            let logs =
                super::get_job_logs(&ok_client, cfg, json!({ "job_id": ok_id.to_string() })).await;
            assert!(!logs.is_error, "{logs:?}");
        }

        // 2. Deleted out-of-prefix imported machine: refused with anti-oracle message under prefix
        // (never leaks real name or imported status).
        let foreign_imp_id = Uuid::new_v4();
        let foreign_imp_mid = Uuid::new_v4();
        let foreign_imp_transport = DeletedMachineJobTransport {
            job_payload: make_deleted_job(
                foreign_imp_id,
                foreign_imp_mid,
                Some("prod-imp"),
                Some(true),
            ),
            log_payload: json!([]),
        };
        let foreign_imp_client = ApiClient::new(&foreign_imp_transport);
        let refused = wait_for_job(
            &foreign_imp_client,
            &prefixed,
            json!({ "job_id": foreign_imp_id.to_string() }),
            None,
        )
        .await;
        assert!(refused.is_error);
        let text = extract_text(&refused);
        assert!(text.contains("--prefix 'ifd-'"), "{text}");
        assert!(!text.contains("imported"), "{text}");
        assert!(!text.contains("prod-imp"), "{text}");

        // 3. Deleted in-prefix imported machine: refused even without --prefix.
        let imp_id = Uuid::new_v4();
        let imp_mid = Uuid::new_v4();
        let imp_transport = DeletedMachineJobTransport {
            job_payload: make_deleted_job(imp_id, imp_mid, Some("ifd-imp"), Some(true)),
            log_payload: json!([]),
        };
        let imp_client = ApiClient::new(&imp_transport);
        for cfg in [&prefixed, &unprefixed] {
            let res = wait_for_job(
                &imp_client,
                cfg,
                json!({ "job_id": imp_id.to_string() }),
                None,
            )
            .await;
            assert!(res.is_error);
            assert!(extract_text(&res).contains("imported"), "{res:?}");
        }

        // 4. Deleted machine with missing isolation metadata: fails closed.
        let missing_meta_id = Uuid::new_v4();
        let missing_meta_mid = Uuid::new_v4();
        let missing_meta_transport = DeletedMachineJobTransport {
            job_payload: make_deleted_job(missing_meta_id, missing_meta_mid, Some("ifd-box"), None),
            log_payload: json!([]),
        };
        let missing_meta_client = ApiClient::new(&missing_meta_transport);
        for cfg in [&prefixed, &unprefixed] {
            let res = wait_for_job(
                &missing_meta_client,
                cfg,
                json!({ "job_id": missing_meta_id.to_string() }),
                None,
            )
            .await;
            assert!(res.is_error, "missing machine_imported must fail closed");
        }
    }
}
