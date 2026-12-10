//! Job polling, boot/guest readiness waiting, and MCP progress reporting helpers.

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

/// Poll `job_id` with gentle backoff (500 ms -> 2 s) until it reaches a terminal state or
/// `timeout` elapses, emitting incremental [`crate::protocol::ProgressEvent`] updates when `progress` is set,
/// then return the terminal [`Job`] and its recent log lines.
pub(super) async fn poll_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    job_id: Uuid,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> ClientResult<(Job, Vec<JobLogLine>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(POLL_INITIAL_MS);
    let mut seen_logs: usize = 0;
    let mut last_status: Option<String> = None;
    loop {
        let job = client.job(job_id).await?;
        let logs = if progress.is_some() || is_finished(&job) {
            client
                .job_log(job_id, Some(RECENT_JOB_LOG_LINES))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        if let Some(sink) = progress {
            let mut emitted_log = false;
            if logs.len() > seen_logs {
                for line in &logs[seen_logs..] {
                    let msg = line.message.trim();
                    if !msg.is_empty() {
                        sink.emit(None, msg);
                        emitted_log = true;
                    }
                }
                seen_logs = logs.len();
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
            return Ok((job, logs));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(ClientError::local(
                format!(
                    "job {job_id} is still {} after {}s",
                    job_state_label(job.state),
                    timeout.as_secs()
                ),
                Some("The job is still running in labd; call wait_for_job to continue waiting."),
            ));
        }
        let sleep_for = delay.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
        delay = Duration::from_millis((delay.as_millis() as u64 * 3 / 2).min(POLL_MAX_MS));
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
            let guest_ready = match wait_for_guest_with_progress(
                client,
                machine.id,
                &machine.name,
                guest_budget,
                opts.wait_for_reboot,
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
