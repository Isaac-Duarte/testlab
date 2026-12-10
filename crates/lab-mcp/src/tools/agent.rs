//! ControlUp agent E2E MCP tool handlers and log-archive extraction.

use std::io::Read as _;
use std::time::Duration;

use lab_core::{Job, JobState};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::poll_job;
use super::{
    DEFAULT_WAIT_SECS, MachineWaitArgs, decode_utf8_prefix, default_true, parse_args,
    resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::resolve_profile;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const DEFAULT_MAX_LOG_FILE_BYTES: usize = 65_536;
const MAX_LOG_TOTAL_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallAgentArgs {
    machine: String,
    profile_id: String,
    #[serde(default)]
    start_on_first_boot: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn install_agent<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: InstallAgentArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let profiles = match client.agent_profiles().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let profile = match resolve_profile(&profiles, Some(&args.profile_id)) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let job = match client
        .agent_action(
            m.id,
            "install",
            Some(json!({
                "profile_id": profile.id,
                "start_on_first_boot": args.start_on_first_boot,
            })),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

pub(super) async fn check_agent_status<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineWaitArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.agent_action(m.id, "check", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

pub(super) async fn uninstall_agent<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineWaitArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.agent_action(m.id, "uninstall", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

async fn finish_agent_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    job: Job,
    wait: bool,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let agent = client.machine_agent(machine_id).await.ok();
            CallToolResult::json_with_error(
                &json!({ "job": job, "agent": agent, "logs": logs }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectAgentLogsArgs {
    machine: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
    max_file_bytes: Option<usize>,
}

pub(super) async fn collect_agent_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CollectAgentLogsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let max_file_bytes = args.max_file_bytes.unwrap_or(DEFAULT_MAX_LOG_FILE_BYTES);
    if max_file_bytes == 0 || max_file_bytes > MAX_LOG_TOTAL_BYTES {
        return CallToolResult::error(format!(
            "max_file_bytes must be between 1 and {MAX_LOG_TOTAL_BYTES} (got {max_file_bytes})."
        ));
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.agent_action(m.id, "logs", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    let (job, job_logs) = match poll_job(client, job.id, timeout, progress).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if job.state != JobState::Succeeded {
        return CallToolResult::json_with_error(&json!({ "job": job, "logs": job_logs }), true);
    }
    let zip_bytes = match client.agent_logs_zip(m.id, job.id).await {
        Ok(b) => b,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    match extract_logs_zip(&zip_bytes, max_file_bytes, MAX_LOG_TOTAL_BYTES) {
        Ok(extracted) => CallToolResult::json(&json!({
            "machine": m.name,
            "job": job,
            "zip_size_bytes": zip_bytes.len(),
            "file_count": extracted.files.len(),
            "total_bytes_returned": extracted.total_bytes,
            "truncated": extracted.truncated,
            "files": extracted.files,
        })),
        Err(msg) => CallToolResult::error(msg),
    }
}

/// Extracted UTF-8 files from a collected agent logs zip archive.
pub struct ExtractedZip {
    pub files: Vec<Value>,
    pub total_bytes: usize,
    pub truncated: bool,
}

/// Extract UTF-8 text entries from a collected agent logs zip archive with strict per-file
/// and total byte caps (using `Read::take` to guard against oversized entries).
pub fn extract_logs_zip(
    zip_bytes: &[u8],
    max_file_bytes: usize,
    max_total_bytes: usize,
) -> Result<ExtractedZip, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("Failed to open collected agent logs zip: {e}"))?;
    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut any_truncated = false;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry #{i}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| format!("Invalid zip entry name at #{i}: {e}"))?
            .into_owned();
        let size_bytes = entry.size();
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        if remaining == 0 {
            any_truncated = true;
            files.push(json!({
                "name": name,
                "size_bytes": size_bytes,
                "truncated": true,
                "omitted": "total extracted log size limit reached",
            }));
            continue;
        }
        let cap = max_file_bytes.min(remaining);
        let mut buf = Vec::with_capacity(cap.min(16 * 1024));
        entry
            .take((cap + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to extract '{name}' from zip: {e}"))?;

        let mut file_truncated = buf.len() > cap;
        if file_truncated {
            buf.truncate(cap);
            any_truncated = true;
        }

        match decode_utf8_prefix(&buf, file_truncated) {
            Some(text) => {
                total_bytes += text.len();
                if size_bytes as usize > text.len() {
                    file_truncated = true;
                    any_truncated = true;
                }
                files.push(json!({
                    "name": name,
                    "size_bytes": size_bytes,
                    "truncated": file_truncated,
                    "content": text,
                }));
            }
            None => {
                files.push(json!({
                    "name": name,
                    "size_bytes": size_bytes,
                    "binary": true,
                }));
            }
        }
    }

    Ok(ExtractedZip {
        files,
        total_bytes,
        truncated: any_truncated,
    })
}
