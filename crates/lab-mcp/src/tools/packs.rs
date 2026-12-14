//! Software packs & standalone runbooks MCP tool handlers, plus bounded zip extraction (§9.8).

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _};

use lab_core::{InstallPackRequest, JobState, RunPackActionRequest, RunRunbookRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::poll_job;
use super::{
    DEFAULT_WAIT_SECS, OsFilterArgs, ToolErr, ToolResult, decode_utf8_prefix, default_true,
    parse_args, resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::{resolve_pack, resolve_pack_profile, resolve_runbook};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const MAX_ZIP_FILE_BYTES: usize = 64 * 1024;
const MAX_ZIP_TOTAL_BYTES: usize = 256 * 1024;
const MAX_ZIP_ENTRIES: usize = 100;

/// One extracted entry from a pack logs or runbook bundle zip.
#[derive(Debug, Clone, Serialize)]
pub struct ExtractedZipFile {
    pub path: String,
    pub size_bytes: u64,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Bounded summary of a downloaded pack logs or runbook bundle zip archive.
#[derive(Debug, Clone, Serialize)]
pub struct ExtractedZip {
    pub archive_bytes: usize,
    pub file_count: usize,
    pub total_extracted_bytes: usize,
    pub truncated: bool,
    pub files: Vec<ExtractedZipFile>,
}

/// Extract bounded UTF-8 text excerpts from a logs/bundle zip archive (`64 KiB/file`,
/// `256 KiB` total).
pub fn extract_logs_zip(bytes: &[u8]) -> Result<ExtractedZip, String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("Invalid zip: {e}"))?;
    let total_entries = archive.len();
    let mut files = Vec::new();
    let mut total_extracted = 0usize;
    let mut truncated = false;

    for idx in 0..total_entries {
        if files.len() >= MAX_ZIP_ENTRIES {
            truncated = true;
            break;
        }
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("Failed reading zip entry {idx}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let path = entry
            .name()
            .map_err(|e| format!("Invalid zip entry path at {idx}: {e}"))?
            .into_owned();
        let size_bytes = entry.size();

        let remaining_total = MAX_ZIP_TOTAL_BYTES.saturating_sub(total_extracted);
        if remaining_total == 0 {
            truncated = true;
            files.push(ExtractedZipFile {
                path,
                size_bytes,
                truncated: true,
                text: None,
                note: Some("omitted: total extraction budget (256 KiB) reached".to_owned()),
            });
            continue;
        }

        let budget = MAX_ZIP_FILE_BYTES.min(remaining_total);
        let mut buf = Vec::with_capacity(budget.min(size_bytes as usize));
        (&mut entry)
            .take((budget + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed decompressing '{path}': {e}"))?;
        let file_truncated = buf.len() > budget;
        if file_truncated {
            buf.truncate(budget);
        }

        match decode_utf8_prefix(&buf, file_truncated) {
            Some(text) => {
                total_extracted += text.len();
                truncated |= file_truncated;
                files.push(ExtractedZipFile {
                    path,
                    size_bytes,
                    truncated: file_truncated,
                    text: Some(text),
                    note: None,
                });
            }
            None => files.push(ExtractedZipFile {
                path,
                size_bytes,
                truncated: false,
                text: None,
                note: Some("binary or non-UTF-8 file omitted".to_owned()),
            }),
        }
    }

    Ok(ExtractedZip {
        archive_bytes: bytes.len(),
        file_count: total_entries,
        total_extracted_bytes: total_extracted,
        truncated,
        files,
    })
}

fn attach_extracted_zip(
    payload: &mut Value,
    ok_key: &str,
    err_key: &str,
    zip_res: crate::error::ClientResult<Vec<u8>>,
) {
    match zip_res {
        Ok(bytes) => match extract_logs_zip(&bytes) {
            Ok(extracted) => payload[ok_key] = json!(extracted),
            Err(e) => payload[err_key] = json!(e),
        },
        Err(e) => payload[err_key] = json!(e.message()),
    }
}

pub(super) async fn list_packs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> ToolResult {
    let args: OsFilterArgs = parse_args(args)?;
    let mut packs = client.packs().await?;
    if let Some(os) = args.os {
        packs.retain(|p| p.supported_os.contains(&os));
    }
    Ok(CallToolResult::json(
        &json!({ "count": packs.len(), "packs": packs }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPackProfilesArgs {
    pack: Option<String>,
}

pub(super) async fn list_pack_profiles<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> ToolResult {
    let args: ListPackProfilesArgs = parse_args(args)?;
    let pack_id = match &args.pack {
        Some(q) => {
            let packs = client.packs().await?;
            Some(resolve_pack(&packs, q)?.id)
        }
        None => None,
    };
    let profiles = client.pack_profiles(pack_id).await?;
    Ok(CallToolResult::json(
        &json!({ "count": profiles.len(), "profiles": profiles }),
    ))
}

pub(super) async fn list_runbooks<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> ToolResult {
    let args: OsFilterArgs = parse_args(args)?;
    let mut runbooks = client.runbooks().await?;
    if let Some(os) = args.os {
        runbooks.retain(|r| r.manifest.os.get(os).is_some());
    }
    Ok(CallToolResult::json(
        &json!({ "count": runbooks.len(), "runbooks": runbooks }),
    ))
}

async fn resolve_machine_and_pack<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    machine_query: &str,
    pack_query: &str,
) -> Result<(lab_core::Machine, lab_core::SoftwarePackSummary), ToolErr> {
    let m = resolve_target_machine(client, config, machine_query).await?;
    let packs = client.packs().await?;
    let pack = resolve_pack(&packs, pack_query)?.clone();
    Ok((m, pack))
}

async fn finish_pack_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    pack: &lab_core::SoftwarePackSummary,
    action: Option<&str>,
    job: lab_core::Job,
    wait_timeout: Option<std::time::Duration>,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let Some(timeout) = wait_timeout else {
        let mut payload = json!({
            "machine_id": machine_id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        });
        if let Some(a) = action {
            payload["action"] = json!(a);
        }
        return Ok(CallToolResult::json(&payload));
    };
    let (done, logs) = poll_job(client, job.id, timeout, progress).await?;
    let failed = done.state != JobState::Succeeded;
    let pack_state = client
        .machine_packs(machine_id)
        .await
        .ok()
        .and_then(|list| list.into_iter().find(|p| p.pack_id == pack.id));
    let mut payload = json!({
        "machine_id": machine_id,
        "pack_id": pack.id,
        "pack_slug": pack.slug,
        "pack": pack_state,
        "job": done,
        "logs": logs,
    });
    if let Some(a) = action {
        payload["action"] = json!(a);
    }
    Ok(CallToolResult::json_with_error(&payload, failed))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallPackArgs {
    machine: String,
    pack: String,
    profile: Option<String>,
    #[serde(default)]
    options: BTreeMap<String, Value>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn install_pack<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: InstallPackArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, 900)?;
    let (m, pack) = resolve_machine_and_pack(client, config, &args.machine, &args.pack).await?;
    let profile_id = resolve_optional_profile(client, pack.id, args.profile.as_deref()).await?;
    let req = InstallPackRequest {
        profile_id,
        options: args.options,
    };
    let job = client.install_pack(m.id, pack.id, &req).await?;
    finish_pack_job(
        client,
        m.id,
        &pack,
        None,
        job,
        args.wait.then_some(timeout),
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UninstallPackArgs {
    machine: String,
    pack: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn uninstall_pack<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: UninstallPackArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let (m, pack) = resolve_machine_and_pack(client, config, &args.machine, &args.pack).await?;
    let job = client.uninstall_pack(m.id, pack.id).await?;
    finish_pack_job(
        client,
        m.id,
        &pack,
        None,
        job,
        args.wait.then_some(timeout),
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckPackHealthArgs {
    machine: String,
    pack: String,
    #[serde(default)]
    cached: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn check_pack_health<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: CheckPackHealthArgs = parse_args(args)?;
    let (m, pack) = resolve_machine_and_pack(client, config, &args.machine, &args.pack).await?;
    if args.cached {
        let pack_state = client
            .machine_packs(m.id)
            .await?
            .into_iter()
            .find(|p| p.pack_id == pack.id);
        return Ok(CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "cached": true,
            "pack": pack_state,
        })));
    }
    let timeout = wait_timeout(config, args.timeout_secs, 120)?;
    let job = client.check_pack_health(m.id, pack.id).await?;
    finish_pack_job(
        client,
        m.id,
        &pack,
        None,
        job,
        args.wait.then_some(timeout),
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectPackLogsArgs {
    machine: String,
    pack: String,
    #[serde(default = "default_true")]
    include_files: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn collect_pack_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: CollectPackLogsArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, 300)?;
    let (m, pack) = resolve_machine_and_pack(client, config, &args.machine, &args.pack).await?;
    let job = client.collect_pack_logs(m.id, pack.id).await?;
    if !args.wait {
        return Ok(CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        })));
    }
    let (done, logs) = poll_job(client, job.id, timeout, progress).await?;
    let failed = done.state != JobState::Succeeded;
    let mut payload = json!({
        "machine_id": m.id,
        "pack_id": pack.id,
        "pack_slug": pack.slug,
        "job": done,
        "logs": logs,
        "download_path": format!("/api/machines/{}/packs/{}/logs/{}", m.id, pack.id, job.id),
    });
    if !failed && args.include_files {
        attach_extracted_zip(
            &mut payload,
            "archive",
            "archive_error",
            client.pack_logs_zip(m.id, pack.id, job.id).await,
        );
    }
    Ok(CallToolResult::json_with_error(&payload, failed))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunPackActionArgs {
    machine: String,
    pack: String,
    action: String,
    #[serde(default)]
    params: BTreeMap<String, Value>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn run_pack_action<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: RunPackActionArgs = parse_args(args)?;
    if args.action.trim().is_empty() {
        return Err(ToolErr::msg("'action' must not be empty."));
    }
    let timeout = wait_timeout(config, args.timeout_secs, 300)?;
    let (m, pack) = resolve_machine_and_pack(client, config, &args.machine, &args.pack).await?;
    let req = RunPackActionRequest {
        params: args.params,
    };
    let job = client
        .run_pack_action(m.id, pack.id, &args.action, &req)
        .await?;
    finish_pack_job(
        client,
        m.id,
        &pack,
        Some(&args.action),
        job,
        args.wait.then_some(timeout),
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunRunbookArgs {
    machine: String,
    runbook: String,
    #[serde(default)]
    params: BTreeMap<String, Value>,
    #[serde(default = "default_true")]
    include_bundle: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn run_runbook<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: RunRunbookArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let runbooks = client.runbooks().await?;
    let rb = resolve_runbook(&runbooks, &args.runbook)?;
    let req = RunRunbookRequest {
        params: args.params,
    };
    let job = client.run_runbook(m.id, &rb.slug, &req).await?;
    if !args.wait {
        return Ok(CallToolResult::json(&json!({
            "machine_id": m.id,
            "runbook_slug": rb.slug,
            "job": job,
        })));
    }
    let (done, logs) = poll_job(client, job.id, timeout, progress).await?;
    let failed = done.state != JobState::Succeeded;
    let result = client.runbook_result(m.id, job.id).await.ok();
    let mut payload = json!({
        "machine_id": m.id,
        "runbook_slug": rb.slug,
        "job": done,
        "logs": logs,
        "result": result,
    });
    if args.include_bundle
        && result
            .as_ref()
            .and_then(|r| r.bundle_url.as_ref())
            .is_some()
    {
        attach_extracted_zip(
            &mut payload,
            "bundle",
            "bundle_error",
            client.runbook_bundle_zip(m.id, job.id).await,
        );
    }
    Ok(CallToolResult::json_with_error(&payload, failed))
}

/// Resolve an optional pack profile reference for `pack_id`:
/// - If `profile_query` is `Some(q)`, resolve within `pack_id`'s profiles (error if missing/ambiguous).
/// - If `profile_query` is `None`, auto-select the sole profile if exactly one exists, else `None`.
pub(super) async fn resolve_optional_profile<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    pack_id: Uuid,
    profile_query: Option<&str>,
) -> Result<Option<Uuid>, ToolErr> {
    let profiles = client.pack_profiles(Some(pack_id)).await?;
    if let Some(q) = profile_query {
        return Ok(Some(resolve_pack_profile(&profiles, Some(q))?.id));
    }
    Ok((profiles.len() == 1).then(|| profiles[0].id))
}
