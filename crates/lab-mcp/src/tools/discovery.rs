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
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const RECENT_MACHINE_JOBS_LIMIT: usize = 20;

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
    let mut machines = match client.machines(true).await {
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
    if let Some(node_id) = args
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        machines.retain(|m| m.node_id == node_id);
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
        Some(mid) => {
            // Enforce both --prefix and non-imported checks (and fail closed if the target
            // machine cannot be verified).
            resolve_target_machine(client, config, &mid.to_string()).await?;
        }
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
            let failed = job.state != JobState::Succeeded;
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
}
