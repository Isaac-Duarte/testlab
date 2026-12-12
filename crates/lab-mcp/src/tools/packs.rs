//! Software packs & standalone runbooks MCP tool handlers, plus bounded zip extraction (§9.8).

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _};

use lab_core::{InstallPackRequest, JobState, OsFamily, RunPackActionRequest, RunRunbookRequest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::poll_job;
use super::{
    DEFAULT_WAIT_SECS, decode_utf8_prefix, default_true, parse_args, resolve_target_machine,
    wait_timeout,
};
use crate::McpConfig;
use crate::helpers::{resolve_pack, resolve_pack_profile, resolve_runbook};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

/// Maximum bytes read from any single file inside a logs/bundle zip returned via MCP.
const MAX_ZIP_FILE_BYTES: usize = 64 * 1024;
/// Maximum total extracted bytes across all files in a logs/bundle zip returned via MCP.
const MAX_ZIP_TOTAL_BYTES: usize = 256 * 1024;
/// Maximum number of file entries returned from a logs/bundle zip.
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
    let reader = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| format!("Invalid zip: {e}"))?;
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
        let mut limited = (&mut entry).take((budget + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed decompressing '{path}': {e}"))?;
        let file_truncated = buf.len() > budget;
        if file_truncated {
            buf.truncate(budget);
        }

        match decode_utf8_prefix(&buf, file_truncated) {
            Some(text) => {
                total_extracted += text.len();
                if file_truncated {
                    truncated = true;
                }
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPacksArgs {
    os: Option<OsFamily>,
}

pub(super) async fn list_packs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    let args: ListPacksArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if let Some(os) = args.os {
        packs.retain(|p| p.supported_os.contains(&os));
    }
    CallToolResult::json(&json!({
        "count": packs.len(),
        "packs": packs,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListPackProfilesArgs {
    pack: Option<String>,
}

pub(super) async fn list_pack_profiles<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    let args: ListPackProfilesArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let pack_id = match &args.pack {
        Some(q) => {
            let packs = match client.packs().await {
                Ok(v) => v,
                Err(e) => return CallToolResult::from_client_error(&e),
            };
            match resolve_pack(&packs, q) {
                Ok(p) => Some(p.id),
                Err(e) => return CallToolResult::from_client_error(&e),
            }
        }
        None => None,
    };
    match client.pack_profiles(pack_id).await {
        Ok(profiles) => CallToolResult::json(&json!({
            "count": profiles.len(),
            "profiles": profiles,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRunbooksArgs {
    os: Option<OsFamily>,
}

pub(super) async fn list_runbooks<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    let args: ListRunbooksArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut runbooks = match client.runbooks().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if let Some(os) = args.os {
        runbooks.retain(|r| r.manifest.os.get(os).is_some());
    }
    CallToolResult::json(&json!({
        "count": runbooks.len(),
        "runbooks": runbooks,
    }))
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
) -> CallToolResult {
    let args: InstallPackArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, 900) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let pack = match resolve_pack(&packs, &args.pack) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let profile_id = match resolve_optional_profile(client, pack.id, args.profile.as_deref()).await
    {
        Ok(id) => id,
        Err(r) => return r,
    };

    let req = InstallPackRequest {
        profile_id,
        options: args.options,
    };
    let job = match client.install_pack(m.id, pack.id, &req).await {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        }));
    }

    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
            let failed = done.state != JobState::Succeeded;
            let pack_state = fetch_machine_pack(client, m.id, pack.id).await;
            CallToolResult::json_with_error(
                &json!({
                    "machine_id": m.id,
                    "pack_id": pack.id,
                    "pack_slug": pack.slug,
                    "pack": pack_state,
                    "job": done,
                    "logs": logs,
                }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: UninstallPackArgs = match parse_args(args) {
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
    let packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let pack = match resolve_pack(&packs, &args.pack) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let job = match client.uninstall_pack(m.id, pack.id).await {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
            let failed = done.state != JobState::Succeeded;
            let pack_state = fetch_machine_pack(client, m.id, pack.id).await;
            CallToolResult::json_with_error(
                &json!({
                    "machine_id": m.id,
                    "pack_id": pack.id,
                    "pack_slug": pack.slug,
                    "pack": pack_state,
                    "job": done,
                    "logs": logs,
                }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: CheckPackHealthArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let pack = match resolve_pack(&packs, &args.pack) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if args.cached {
        let list = match client.machine_packs(m.id).await {
            Ok(v) => v,
            Err(e) => return CallToolResult::from_client_error(&e),
        };
        let pack_state = list.into_iter().find(|p| p.pack_id == pack.id);
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "cached": true,
            "pack": pack_state,
        }));
    }

    let timeout = match wait_timeout(config, args.timeout_secs, 120) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let job = match client.check_pack_health(m.id, pack.id).await {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
            let failed = done.state != JobState::Succeeded;
            let pack_state = fetch_machine_pack(client, m.id, pack.id).await;
            CallToolResult::json_with_error(
                &json!({
                    "machine_id": m.id,
                    "pack_id": pack.id,
                    "pack_slug": pack.slug,
                    "pack": pack_state,
                    "job": done,
                    "logs": logs,
                }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: CollectPackLogsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, 300) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let pack = match resolve_pack(&packs, &args.pack) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let job = match client.collect_pack_logs(m.id, pack.id).await {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "job": job,
        }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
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
                match client.pack_logs_zip(m.id, pack.id, job.id).await {
                    Ok(bytes) => match extract_logs_zip(&bytes) {
                        Ok(extracted) => {
                            payload["archive"] = json!(extracted);
                        }
                        Err(e) => {
                            payload["archive_error"] = json!(e);
                        }
                    },
                    Err(e) => {
                        payload["archive_error"] = json!(e.message());
                    }
                }
            }
            CallToolResult::json_with_error(&payload, failed)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: RunPackActionArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.action.trim().is_empty() {
        return CallToolResult::error("'action' must not be empty.");
    }
    let timeout = match wait_timeout(config, args.timeout_secs, 300) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let packs = match client.packs().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let pack = match resolve_pack(&packs, &args.pack) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let req = RunPackActionRequest {
        params: args.params,
    };
    let job = match client
        .run_pack_action(m.id, pack.id, &args.action, &req)
        .await
    {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "action": args.action,
            "job": job,
        }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
            let failed = done.state != JobState::Succeeded;
            let pack_state = fetch_machine_pack(client, m.id, pack.id).await;
            CallToolResult::json_with_error(
                &json!({
                    "machine_id": m.id,
                    "pack_id": pack.id,
                    "pack_slug": pack.slug,
                    "action": args.action,
                    "pack": pack_state,
                    "job": done,
                    "logs": logs,
                }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: RunRunbookArgs = match parse_args(args) {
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
    let runbooks = match client.runbooks().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let rb = match resolve_runbook(&runbooks, &args.runbook) {
        Ok(r) => r,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let req = RunRunbookRequest {
        params: args.params,
    };
    let job = match client.run_runbook(m.id, &rb.slug, &req).await {
        Ok(j) => j,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "machine_id": m.id,
            "runbook_slug": rb.slug,
            "job": job,
        }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((done, logs)) => {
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
                match client.runbook_bundle_zip(m.id, job.id).await {
                    Ok(bytes) => match extract_logs_zip(&bytes) {
                        Ok(extracted) => {
                            payload["bundle"] = json!(extracted);
                        }
                        Err(e) => {
                            payload["bundle_error"] = json!(e);
                        }
                    },
                    Err(e) => {
                        payload["bundle_error"] = json!(e.message());
                    }
                }
            }
            CallToolResult::json_with_error(&payload, failed)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

/// Resolve an optional pack profile reference for `pack_id`:
/// - If `profile_query` is `Some(q)`, resolve within `pack_id`'s profiles (error if missing/ambiguous).
/// - If `profile_query` is `None`, auto-select the pack's `is_default` profile if present, else the
///   sole profile if exactly one exists, else `None`.
pub(super) async fn resolve_optional_profile<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    pack_id: Uuid,
    profile_query: Option<&str>,
) -> Result<Option<Uuid>, CallToolResult> {
    let profiles = client
        .pack_profiles(Some(pack_id))
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    if let Some(q) = profile_query {
        let p = resolve_pack_profile(&profiles, Some(q))
            .map_err(|e| CallToolResult::from_client_error(&e))?;
        return Ok(Some(p.id));
    }
    if profiles.len() == 1 {
        return Ok(Some(profiles[0].id));
    }
    Ok(None)
}

async fn fetch_machine_pack<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    pack_id: Uuid,
) -> Option<lab_core::MachinePackDetail> {
    client
        .machine_packs(machine_id)
        .await
        .ok()
        .and_then(|list| list.into_iter().find(|p| p.pack_id == pack_id))
}
