//! Job polling, boot/guest readiness waiting, and MCP progress reporting helpers.

use std::future::Future;
use std::time::Duration;

use lab_core::{Job, JobLogLine, JobState, Machine, WaitGuestRequest, WaitGuestResponse};
use serde_json::json;
use uuid::Uuid;

use crate::McpConfig;
use crate::error::{ClientError, ClientResult};
use crate::helpers::{is_finished, job_state_label};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const POLL_INITIAL_MS: u64 = 500;
const POLL_MAX_MS: u64 = 2000;
const MAX_CONSECUTIVE_TRANSIENT: u32 = 5;
const TRANSIENT_BACKOFF_STEP_MS: u64 = 200;
const RECENT_JOB_LOG_LINES: u32 = 50;

pub(super) const DEFAULT_GUEST_WAIT_SECS: u32 = 120;
pub(super) const MAX_GUEST_WAIT_SECS: u32 = 600;
const GUEST_WAIT_PROGRESS_CHUNK_SECS: u32 = 10;
const GUEST_WAIT_REBOOT_FIRST_CHUNK_SECS: u32 = 30;

pub(super) fn emit_progress(
    progress: Option<&ProgressSink>,
    total: Option<f64>,
    message: impl Into<String>,
) {
    if let Some(sink) = progress {
        sink.emit(total, message);
    }
}

/// Format a concise status line for a [`Job`].
fn job_status_summary(job: &Job) -> String {
    let label = job
        .step_label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!job.message.trim().is_empty()).then_some(job.message.as_str()));
    match (job.progress, label) {
        (Some(p), Some(msg)) => format!("[{:.0}%] {msg}", (p * 100.0).clamp(0.0, 100.0)),
        (None, Some(msg)) => msg.to_owned(),
        (Some(p), None) => format!(
            "[{:.0}%] Job {}",
            (p * 100.0).clamp(0.0, 100.0),
            job_state_label(job.state)
        ),
        (None, None) => format!("Job {}", job_state_label(job.state)),
    }
}

/// Compute the index into `curr` where genuinely unseen log lines start, using longest
/// suffix-prefix overlap against `prev` so sliding 50-line windows keep emitting past line 50.
fn unseen_log_start(prev: &[JobLogLine], curr: &[JobLogLine]) -> usize {
    let max_overlap = prev.len().min(curr.len());
    for overlap in (1..=max_overlap).rev() {
        let prev_suffix = &prev[prev.len() - overlap..];
        let matches = prev_suffix
            .iter()
            .zip(curr.iter().take(overlap))
            .all(|(p, c)| p.at == c.at && p.message == c.message);
        if matches {
            return overlap;
        }
    }
    0
}

/// Outcome of polling a job until either a terminal state is reached or the timeout elapses.
#[derive(Debug)]
pub(super) enum PollJobOutcome {
    /// The job reached a terminal state (`succeeded`, `failed`, or `cancelled`).
    Finished(Job, Vec<JobLogLine>),
    /// `timeout` elapsed while the job was still queued or running.
    TimedOut {
        job: Job,
        logs: Vec<JobLogLine>,
        waited_secs: u64,
    },
}

fn job_timeout_error(job_id: Uuid, job: &Job, waited_secs: u64) -> ClientError {
    ClientError::local(
        format!(
            "job {job_id} is still {} after {waited_secs}s",
            job_state_label(job.state),
        ),
        Some(
            "The job is still running; call wait_for_job with a suitable timeout_secs to continue waiting.",
        ),
    )
}

/// Poll `job_id` with gentle backoff (500 ms -> 2 s) until it reaches a terminal state or
/// `timeout` elapses, retrying transient gateway/rate-limit/transport blips
/// (`429`/`502`/`503`/`504`/`Unreachable`), emitting incremental
/// [`crate::protocol::ProgressEvent`] updates when `progress` is set, and returning either the
/// finished job or a timeout snapshot with recent log lines.
pub(super) async fn poll_job_outcome_with_clock<T, N, S, SFut>(
    client: &ApiClient<'_, T>,
    job_id: Uuid,
    timeout: Duration,
    progress: Option<&ProgressSink>,
    mut now_fn: N,
    mut sleep_fn: S,
) -> ClientResult<PollJobOutcome>
where
    T: ApiTransport + ?Sized,
    N: FnMut() -> tokio::time::Instant,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let deadline = now_fn() + timeout;
    let mut delay = Duration::from_millis(POLL_INITIAL_MS);
    let mut consecutive_transient: u32 = 0;
    let mut prev_logs: Vec<JobLogLine> = Vec::new();
    let mut last_status: Option<String> = None;
    loop {
        let job = match client.job(job_id).await {
            Ok(job) => {
                consecutive_transient = 0;
                job
            }
            Err(err) if err.is_transient_poll_error() => {
                consecutive_transient += 1;
                let now = now_fn();
                if consecutive_transient >= MAX_CONSECUTIVE_TRANSIENT || now >= deadline {
                    return Err(err);
                }
                let backoff = Duration::from_millis(
                    TRANSIENT_BACKOFF_STEP_MS * u64::from(consecutive_transient),
                )
                .min(deadline.saturating_duration_since(now));
                sleep_fn(backoff).await;
                continue;
            }
            Err(err) => return Err(err),
        };

        let fetched_logs = if progress.is_some() || is_finished(&job) {
            client
                .job_log(job_id, Some(RECENT_JOB_LOG_LINES))
                .await
                .ok()
        } else {
            None
        };

        if let Some(sink) = progress {
            let mut emitted_log = false;
            if let Some(ref logs) = fetched_logs {
                let start = unseen_log_start(&prev_logs, logs);
                for line in &logs[start..] {
                    let msg = line.message.trim();
                    if !msg.is_empty() {
                        sink.emit(None, msg);
                        emitted_log = true;
                    }
                }
                if !logs.is_empty() {
                    prev_logs.clone_from(logs);
                }
            }
            let status = job_status_summary(&job);
            if !emitted_log && last_status.as_deref() != Some(status.as_str()) {
                sink.emit(None, status.clone());
                last_status = Some(status);
            }
            if is_finished(&job) {
                let done_msg = format!("Job {}", job_state_label(job.state));
                if last_status.as_deref() != Some(done_msg.as_str()) {
                    sink.emit(None, done_msg);
                }
            }
        }

        if is_finished(&job) {
            return Ok(PollJobOutcome::Finished(
                job,
                fetched_logs.unwrap_or_default(),
            ));
        }
        let now = now_fn();
        if now >= deadline {
            let logs = match fetched_logs {
                Some(logs) => logs,
                None => client
                    .job_log(job_id, Some(RECENT_JOB_LOG_LINES))
                    .await
                    .unwrap_or_default(),
            };
            return Ok(PollJobOutcome::TimedOut {
                job,
                logs,
                waited_secs: timeout.as_secs(),
            });
        }
        let sleep_for = delay.min(deadline.saturating_duration_since(now));
        sleep_fn(sleep_for).await;
        delay = Duration::from_millis((delay.as_millis() as u64 * 3 / 2).min(POLL_MAX_MS));
    }
}

/// Poll `job_id` with gentle backoff (500 ms -> 2 s) until it reaches a terminal state or
/// `timeout` elapses, retrying transient gateway/rate-limit/transport blips
/// (`429`/`502`/`503`/`504`/`Unreachable`), emitting incremental
/// [`crate::protocol::ProgressEvent`] updates when `progress` is set, then return the terminal
/// [`Job`] and its recent log lines.
pub(super) async fn poll_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    job_id: Uuid,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> ClientResult<(Job, Vec<JobLogLine>)> {
    poll_job_with_clock(
        client,
        job_id,
        timeout,
        progress,
        tokio::time::Instant::now,
        tokio::time::sleep,
    )
    .await
}

async fn poll_job_with_clock<T, N, S, SFut>(
    client: &ApiClient<'_, T>,
    job_id: Uuid,
    timeout: Duration,
    progress: Option<&ProgressSink>,
    now_fn: N,
    sleep_fn: S,
) -> ClientResult<(Job, Vec<JobLogLine>)>
where
    T: ApiTransport + ?Sized,
    N: FnMut() -> tokio::time::Instant,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    match poll_job_outcome_with_clock(client, job_id, timeout, progress, now_fn, sleep_fn).await? {
        PollJobOutcome::Finished(job, logs) => Ok((job, logs)),
        PollJobOutcome::TimedOut {
            job, waited_secs, ..
        } => Err(job_timeout_error(job_id, &job, waited_secs)),
    }
}

pub(super) async fn finish_machine_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    job: Job,
    wait: bool,
    timeout: Duration,
    refetch_machine: bool,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            if refetch_machine
                && !failed
                && let Ok(machine) = client.machine(machine_id).await
            {
                return CallToolResult::json(&json!({
                    "machine": machine,
                    "job": job,
                    "logs": logs,
                }));
            }
            CallToolResult::json_with_error(&json!({ "job": job, "logs": logs }), failed)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) struct BootWaitOptions {
    pub(super) wait: bool,
    pub(super) wait_for_guest: bool,
    pub(super) wait_for_reboot: bool,
    pub(super) timeout: Duration,
}

/// Whether a completed boot/reboot job still needs `guest_wait(wait_for_reboot=true)`
/// drop-detection.
///
/// Normally `labd`'s `RebootMachine` job already waits for the guest agent to come back from the
/// new boot (finishing with `"<name> restarted (...)"`), so running drop-detection again would
/// sit through the full 25 s drop timeout waiting for a disconnect that already happened.
/// Only when `labd` returned immediately without waiting (`!has_agent` or `ready_timeout_secs == 0`,
/// finishing with `"<name> is rebooting"`) is drop-detection still needed.
fn needs_reboot_drop_wait(opts: &BootWaitOptions, job: &Job) -> bool {
    opts.wait_for_reboot && job.message.ends_with(" is rebooting")
}

pub(super) async fn finish_boot_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    machine: &Machine,
    job: Job,
    opts: BootWaitOptions,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !opts.wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    let started = tokio::time::Instant::now();
    match poll_job(client, job.id, opts.timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let refreshed = if !failed {
                client.machine(machine.id).await.ok()
            } else {
                None
            };
            if failed || !opts.wait_for_guest {
                if let Some(m) = refreshed {
                    return CallToolResult::json(&json!({
                        "machine": m,
                        "job": job,
                        "logs": logs,
                    }));
                }
                return CallToolResult::json_with_error(
                    &json!({ "job": job, "logs": logs }),
                    failed,
                );
            }
            let remaining_secs = opts
                .timeout
                .saturating_sub(started.elapsed())
                .as_secs()
                .clamp(1, 600) as u32;
            let guest_budget = match config.max_sync_wait_secs() {
                Some(cap) => remaining_secs.min(cap.clamp(1, 600) as u32),
                None => remaining_secs.min(180),
            };
            let wait_for_reboot = needs_reboot_drop_wait(&opts, &job);
            let guest_ready = match wait_for_guest_with_progress(
                client,
                machine.id,
                &machine.name,
                guest_budget,
                wait_for_reboot,
                progress,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return CallToolResult::from_client_error(&e),
            };
            let refreshed = client.machine(machine.id).await.ok().or(refreshed);
            CallToolResult::json(&json!({
                "machine": refreshed,
                "job": job,
                "logs": logs,
                "guest_ready": guest_ready,
            }))
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn wait_for_guest_with_progress<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    machine_name: &str,
    total_timeout_secs: u32,
    wait_for_reboot: bool,
    progress: Option<&ProgressSink>,
) -> ClientResult<WaitGuestResponse> {
    let started = tokio::time::Instant::now();
    let total_budget = Duration::from_secs(u64::from(total_timeout_secs));
    let deadline = started + total_budget;

    if wait_for_reboot {
        emit_progress(
            progress,
            None,
            format!("Waiting for '{machine_name}' to reboot and QEMU guest agent to respond..."),
        );
    } else {
        emit_progress(
            progress,
            None,
            format!("Waiting for QEMU guest agent on '{machine_name}'..."),
        );
    }

    let mut first = true;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        let rem_secs = remaining.as_secs().clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32;
        let chunk_secs = if progress.is_some() {
            let max_chunk = if first && wait_for_reboot {
                GUEST_WAIT_REBOOT_FIRST_CHUNK_SECS
            } else {
                GUEST_WAIT_PROGRESS_CHUNK_SECS
            };
            rem_secs.min(max_chunk)
        } else {
            rem_secs
        };

        let resp = client
            .wait_guest(
                machine_id,
                &WaitGuestRequest {
                    timeout_secs: Some(chunk_secs),
                    wait_for_reboot: first && wait_for_reboot,
                },
            )
            .await?;
        first = false;

        if resp.ready {
            emit_progress(
                progress,
                None,
                format!("QEMU guest agent on '{machine_name}' is ready."),
            );
            return Ok(WaitGuestResponse {
                ready: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            emit_progress(
                progress,
                None,
                format!(
                    "Timed out after {total_timeout_secs}s waiting for QEMU guest agent on '{machine_name}'."
                ),
            );
            return Ok(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        emit_progress(
            progress,
            None,
            format!(
                "Waiting for QEMU guest agent on '{machine_name}' ({}s / {total_timeout_secs}s)...",
                started.elapsed().as_secs()
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::JobKind;

    fn sample_reboot_job(message: &str) -> Job {
        serde_json::from_value(json!({
            "id": Uuid::nil(),
            "kind": JobKind::RebootMachine,
            "state": JobState::Succeeded,
            "machine_id": Uuid::nil(),
            "user_id": Uuid::nil(),
            "message": message,
            "progress": 1.0,
            "eta_seconds": null,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:12Z",
        }))
        .expect("sample job deserializes")
    }

    #[test]
    fn needs_reboot_drop_wait_skips_when_job_already_waited() {
        let opts = BootWaitOptions {
            wait: true,
            wait_for_guest: true,
            wait_for_reboot: true,
            timeout: Duration::from_secs(60),
        };
        let waited = sample_reboot_job("ubuntu-desk restarted (Linux answered after 11 s)");
        assert!(!needs_reboot_drop_wait(&opts, &waited));

        let unwaited = sample_reboot_job("ubuntu-desk is rebooting");
        assert!(needs_reboot_drop_wait(&opts, &unwaited));

        let start_opts = BootWaitOptions {
            wait_for_reboot: false,
            ..opts
        };
        assert!(!needs_reboot_drop_wait(&start_opts, &unwaited));
    }

    #[test]
    fn unseen_log_start_tracks_sliding_50_line_window_without_stopping_or_duplicating() {
        let make = |n: u32| -> JobLogLine {
            let mins = n / 60;
            let secs = n % 60;
            serde_json::from_value(json!({
                "at": format!("2026-01-01T00:{mins:02}:{secs:02}Z"),
                "message": format!("line-{n}"),
            }))
            .expect("sample log line deserializes")
        };

        // Initial 50 lines (1..=50).
        let w1: Vec<JobLogLine> = (1..=50).map(make).collect();
        assert_eq!(unseen_log_start(&[], &w1), 0);

        // Identical poll -> 0 new lines.
        assert_eq!(unseen_log_start(&w1, &w1), 50);

        // 3 new lines slide the 50-line window to 4..=53 -> only lines 51, 52, 53 are unseen!
        let w2: Vec<JobLogLine> = (4..=53).map(make).collect();
        let start = unseen_log_start(&w1, &w2);
        assert_eq!(start, 47);
        let new_msgs: Vec<&str> = w2[start..].iter().map(|l| l.message.as_str()).collect();
        assert_eq!(new_msgs, vec!["line-51", "line-52", "line-53"]);

        // Disjoint jump (>50 new lines in one interval) -> all 50 visible lines are unseen.
        let w3: Vec<JobLogLine> = (120..=169).map(make).collect();
        assert_eq!(unseen_log_start(&w2, &w3), 0);
    }

    struct ScriptedJobTransport {
        job_responses:
            std::sync::Mutex<std::collections::VecDeque<ClientResult<serde_json::Value>>>,
        log_response: serde_json::Value,
        job_calls: std::sync::atomic::AtomicUsize,
        log_calls: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedJobTransport {
        fn new(responses: Vec<ClientResult<serde_json::Value>>) -> Self {
            Self::with_logs(responses, json!([]))
        }

        fn with_logs(
            responses: Vec<ClientResult<serde_json::Value>>,
            log_response: serde_json::Value,
        ) -> Self {
            Self {
                job_responses: std::sync::Mutex::new(responses.into()),
                log_response,
                job_calls: std::sync::atomic::AtomicUsize::new(0),
                log_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ApiTransport for ScriptedJobTransport {
        async fn request_json(
            &self,
            method: crate::HttpMethod,
            path: &str,
            _body: Option<serde_json::Value>,
            _timeout: Option<Duration>,
        ) -> ClientResult<serde_json::Value> {
            assert_eq!(method, crate::HttpMethod::Get);
            if path.contains("/log") {
                self.log_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(self.log_response.clone());
            }
            self.job_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.job_responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra job poll")
        }

        async fn get_bytes(
            &self,
            _path: &str,
            _timeout: Option<Duration>,
        ) -> ClientResult<Vec<u8>> {
            unreachable!()
        }
    }

    fn job_json(id: Uuid, state: &str) -> serde_json::Value {
        json!({
            "id": id,
            "kind": "start_machine",
            "state": state,
            "machine_id": null,
            "user_id": Uuid::nil(),
            "message": state,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        })
    }

    fn api_err(status: u16) -> ClientError {
        ClientError::Api {
            status,
            error: lab_core::ApiError {
                code: "backend".into(),
                message: format!("http {status}"),
                hint: None,
                field: None,
            },
        }
    }

    async fn run_poll_outcome(
        transport: &ScriptedJobTransport,
        id: Uuid,
        timeout: Duration,
    ) -> (ClientResult<PollJobOutcome>, Vec<Duration>) {
        let client = ApiClient::new(transport);
        let base = tokio::time::Instant::now();
        let elapsed = std::sync::Arc::new(std::sync::Mutex::new(Duration::ZERO));
        let sleeps = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
        let (e_now, e_sleep, s_rec) = (
            std::sync::Arc::clone(&elapsed),
            std::sync::Arc::clone(&elapsed),
            std::sync::Arc::clone(&sleeps),
        );
        let res = poll_job_outcome_with_clock(
            &client,
            id,
            timeout,
            None,
            move || base + *e_now.lock().unwrap(),
            move |d| {
                s_rec.lock().unwrap().push(d);
                *e_sleep.lock().unwrap() += d;
                std::future::ready(())
            },
        )
        .await;
        let recorded = std::mem::take(&mut *sleeps.lock().unwrap());
        (res, recorded)
    }

    async fn run_poll_job(
        transport: &ScriptedJobTransport,
        id: Uuid,
        timeout: Duration,
    ) -> (ClientResult<(Job, Vec<JobLogLine>)>, Vec<Duration>) {
        let (res, sleeps) = run_poll_outcome(transport, id, timeout).await;
        let mapped = res.and_then(|o| match o {
            PollJobOutcome::Finished(j, l) => Ok((j, l)),
            PollJobOutcome::TimedOut {
                job, waited_secs, ..
            } => Err(job_timeout_error(id, &job, waited_secs)),
        });
        (mapped, sleeps)
    }

    fn ms(v: &[u64]) -> Vec<Duration> {
        v.iter().copied().map(Duration::from_millis).collect()
    }

    #[tokio::test]
    async fn poll_job_retries_transient_429_502_503_504_unreachable_and_resets_counter() {
        let id = Uuid::new_v4();
        let transport = ScriptedJobTransport::new(vec![
            Err(api_err(429)),
            Err(api_err(502)),
            Err(api_err(503)),
            Ok(job_json(id, "running")),
            Err(api_err(504)),
            Err(ClientError::Unreachable {
                url: "http://127.0.0.1:7610".into(),
                detail: "connection reset".into(),
            }),
            Ok(job_json(id, "succeeded")),
        ]);
        let (res, sleeps) = run_poll_job(&transport, id, Duration::from_secs(30)).await;
        let (done, logs) = res.unwrap();
        assert_eq!(done.state, JobState::Succeeded);
        assert!(logs.is_empty());
        assert_eq!(
            transport
                .job_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            7
        );
        assert_eq!(sleeps, ms(&[200, 400, 600, 500, 200, 400]));
    }

    #[tokio::test]
    async fn poll_job_fails_after_max_consecutive_transient_errors_or_non_transient_status() {
        let id = Uuid::new_v4();
        let transport = ScriptedJobTransport::new((0..5).map(|_| Err(api_err(503))).collect());
        let (res, sleeps) = run_poll_job(&transport, id, Duration::from_secs(30)).await;
        assert!(matches!(
            res.unwrap_err(),
            ClientError::Api { status: 503, .. }
        ));
        assert_eq!(
            transport
                .job_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            5
        );
        assert_eq!(sleeps, ms(&[200, 400, 600, 800]));

        let missing = ScriptedJobTransport::new(vec![Err(api_err(404))]);
        let (res, sleeps) = run_poll_job(&missing, id, Duration::from_secs(30)).await;
        assert!(matches!(
            res.unwrap_err(),
            ClientError::Api { status: 404, .. }
        ));
        assert_eq!(
            missing.job_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(sleeps.is_empty());
    }

    #[tokio::test]
    async fn poll_job_stops_retrying_transient_errors_when_deadline_elapses() {
        let id = Uuid::new_v4();
        let transport = ScriptedJobTransport::new((0..3).map(|_| Err(api_err(502))).collect());
        let (res, sleeps) = run_poll_job(&transport, id, Duration::from_millis(300)).await;
        assert!(matches!(
            res.unwrap_err(),
            ClientError::Api { status: 502, .. }
        ));
        assert_eq!(
            transport
                .job_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );
        assert_eq!(sleeps, ms(&[200, 100]));
    }

    #[tokio::test]
    async fn poll_job_outcome_returns_latest_job_logs_and_waited_secs_on_timeout() {
        let id = Uuid::new_v4();
        let mut step1 = job_json(id, "running");
        step1["progress"] = json!(0.25);
        step1["step_label"] = json!("Creating disk");
        let mut step2 = job_json(id, "running");
        step2["progress"] = json!(0.6);
        step2["step_label"] = json!("Installing OS");
        step2["message"] = json!("Windows setup 60%");
        step2["eta_seconds"] = json!(240);

        let logs_payload = json!([
            { "at": "2026-01-01T00:00:01Z", "message": "Booted installer ISO" },
            { "at": "2026-01-01T00:00:02Z", "message": "Windows setup 60%" }
        ]);
        let transport = ScriptedJobTransport::with_logs(
            vec![Ok(step1), Ok(step2.clone()), Ok(step2)],
            logs_payload,
        );
        let (res, sleeps) = run_poll_outcome(&transport, id, Duration::from_secs(1)).await;
        match res.unwrap() {
            PollJobOutcome::TimedOut {
                job,
                logs,
                waited_secs,
            } => {
                assert_eq!(job.id, id);
                assert_eq!(job.state, JobState::Running);
                assert_eq!(job.step_label.as_deref(), Some("Installing OS"));
                assert_eq!(job.eta_seconds, Some(240));
                assert_eq!(waited_secs, 1);
                assert_eq!(logs.len(), 2);
                assert_eq!(logs[1].message, "Windows setup 60%");
            }
            PollJobOutcome::Finished(..) => panic!("expected TimedOut outcome"),
        }
        assert_eq!(
            transport
                .log_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(sleeps, ms(&[500, 500]));
    }

    #[tokio::test]
    async fn poll_job_wrapper_returns_timeout_error_with_timeout_secs_hint() {
        let id = Uuid::new_v4();
        let transport =
            ScriptedJobTransport::new((0..3).map(|_| Ok(job_json(id, "running"))).collect());
        let (res, _) = run_poll_job(&transport, id, Duration::from_secs(1)).await;
        let err = res.unwrap_err();
        assert!(err.message().contains("is still running after 1s"), "{err}");
        let hint = err.hint().unwrap();
        assert!(
            hint.contains("wait_for_job") && hint.contains("timeout_secs"),
            "{hint}"
        );
    }
}
