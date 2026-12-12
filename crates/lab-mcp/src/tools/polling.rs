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
    let mut prev_logs: Vec<JobLogLine> = Vec::new();
    let mut last_status: Option<String> = None;
    loop {
        let job = client.job(job_id).await?;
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
            return Ok((job, fetched_logs.unwrap_or_default()));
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
}
