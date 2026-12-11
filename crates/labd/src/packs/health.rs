//! Two-tier structured health check parser, post-install settling loop, `deferred_start`
//! lifecycle, and `on_revert` / `on_boot` triggers (§9.4).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use lab_core::{
    HealthState, LabError, LabResult, Machine, MachineState, PackManifest, PackShell, Provider,
    StructuredHealthResult,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::runner::{GuestScriptRunner, ScriptRunSpec};
use super::scrub::Scrub;
use super::store::{self, UpsertMachinePack};
use crate::db;
use crate::state::AppState;

/// Default post-install health settling window (90s) and polling cadence (5s).
pub const DEFAULT_POST_CHECK_WAIT_SECS: u32 = 90;
pub const POST_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_HEALTH_TIMEOUT_SECS: u32 = 60;
/// Minimum throttle interval between automatic `on_boot` health checks per machine.
const ON_BOOT_THROTTLE: Duration = Duration::from_secs(30);

static LAST_BOOT_CHECK: LazyLock<Mutex<HashMap<Uuid, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Outcome of parsing a Tier-1 exit code and optional Tier-2 JSON health payload.
#[derive(Debug, Clone)]
pub struct ParsedHealth {
    pub state: HealthState,
    pub healthy: bool,
    pub version: Option<String>,
    pub summary: Option<String>,
    pub deferred_cleared: bool,
    pub structured: Option<StructuredHealthResult>,
}

/// Parse a health check's exit code + optional `$LAB_RESULT_FILE` + stdout into a scrubbed
/// [`ParsedHealth`].
///
/// Tier 2 (`$LAB_RESULT_FILE` preferred, stdout JSON fallback) is validated against the 64 KiB
/// payload cap and 32-check limit and scrubbed before returning.
/// Tier 1 exit-code baseline when no Tier 2 JSON is provided:
/// - `0` => `installed`, `healthy = true`
/// - `1` => `installed`, `healthy = false`
/// - `2` => `degraded`, `healthy = false`
/// - `3` => `not_installed`, `healthy = false`
/// - other => check execution error (preserves previous install state)
pub fn parse_health_result(
    exit_code: i32,
    result_file: Option<&str>,
    stdout: &str,
    stderr: &str,
    scrub: &Scrub,
) -> LabResult<ParsedHealth> {
    // Tier 2 preferred: $LAB_RESULT_FILE
    if let Some(raw) = result_file.map(str::trim).filter(|s| !s.is_empty()) {
        let mut structured = StructuredHealthResult::from_json_bounded(raw)?;
        scrub.structured_health(&mut structured);
        structured.validate()?;
        return Ok(ParsedHealth {
            state: structured.state,
            healthy: structured.healthy,
            version: structured.version.clone(),
            summary: structured.summary.clone(),
            deferred_cleared: structured.deferred_cleared,
            structured: Some(structured),
        });
    }

    // Tier 2 fallback: JSON object on stdout (skipping PowerShell #< CLIXML banners if any).
    if let Some(candidate) = extract_stdout_json(stdout)
        && let Ok(mut structured) = StructuredHealthResult::from_json_bounded(candidate)
    {
        scrub.structured_health(&mut structured);
        if structured.validate().is_ok() {
            return Ok(ParsedHealth {
                state: structured.state,
                healthy: structured.healthy,
                version: structured.version.clone(),
                summary: structured.summary.clone(),
                deferred_cleared: structured.deferred_cleared,
                structured: Some(structured),
            });
        }
    }

    // Tier 1: universal exit-code baseline.
    let first_line = stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|s| scrub.text(s));
    match exit_code {
        0 => Ok(ParsedHealth {
            state: HealthState::Installed,
            healthy: true,
            version: None,
            summary: first_line,
            deferred_cleared: true,
            structured: None,
        }),
        1 => Ok(ParsedHealth {
            state: HealthState::Installed,
            healthy: false,
            version: None,
            summary: first_line,
            deferred_cleared: false,
            structured: None,
        }),
        2 => Ok(ParsedHealth {
            state: HealthState::Degraded,
            healthy: false,
            version: None,
            summary: first_line,
            deferred_cleared: false,
            structured: None,
        }),
        3 => Ok(ParsedHealth {
            state: HealthState::NotInstalled,
            healthy: false,
            version: None,
            summary: first_line,
            deferred_cleared: false,
            structured: None,
        }),
        other => {
            let detail = if !stderr.trim().is_empty() {
                scrub.text(stderr.trim())
            } else if !stdout.trim().is_empty() {
                scrub.text(stdout.trim())
            } else {
                format!("health check exited with code {other}")
            };
            Err(LabError::backend(
                format!("Pack health check failed (exit {other}): {detail}"),
                Some("Inspect the pack's health_check script or check the guest VM."),
            ))
        }
    }
}

fn extract_stdout_json(stdout: &str) -> Option<&str> {
    let trimmed = stdout.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

/// Run one `health_check` execution via [`GuestScriptRunner`] and parse its result.
pub async fn probe_once(
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    manifest: &PackManifest,
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
    scrub: &Scrub,
    cancellation: Option<CancellationToken>,
) -> LabResult<ParsedHealth> {
    let os_spec = manifest.os.get(machine.os).ok_or_else(|| {
        LabError::invalid(
            format!("pack '{}' does not support {:?}", manifest.slug, machine.os),
            None,
        )
    })?;
    let hook = os_spec.health_check.as_ref().ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' has no health_check hook for {:?}",
                manifest.slug, machine.os
            ),
            None,
        )
    })?;
    let shell = hook.shell.or(os_spec.shell).unwrap_or(match machine.os {
        lab_core::OsFamily::Windows => PackShell::Powershell,
        lab_core::OsFamily::Linux | lab_core::OsFamily::MacOs => PackShell::Sh,
    });
    let timeout = Duration::from_secs(u64::from(
        hook.timeout_secs.unwrap_or(DEFAULT_HEALTH_TIMEOUT_SECS),
    ));

    let runner = GuestScriptRunner::new(provider);
    let out = runner
        .run(
            &ScriptRunSpec {
                backend_ref: machine.backend_ref.clone(),
                os: machine.os,
                shell,
                slug: manifest.slug.clone(),
                hook_name: "health-check".to_owned(),
                script: hook.script.clone(),
                params: params.clone(),
                options: options.clone(),
                artifact: None,
                timeout,
                tee_to_log_dir: false,
                want_result_file: true,
                want_bundle_dir: false,
                cancellation,
            },
            scrub,
        )
        .await?;

    parse_health_result(
        out.exit_code,
        out.result_file.as_deref(),
        &out.stdout,
        &out.stderr,
        scrub,
    )
}

/// Apply a [`ParsedHealth`] outcome onto `machine_packs`, preserving `deferred_start` until
/// `deferred_cleared == true` (or the pack becomes `not_installed`).
#[expect(
    clippy::too_many_arguments,
    reason = "clear fields for updating machine_packs health state"
)]
pub async fn persist_health(
    db: &db::Db,
    machine_id: Uuid,
    pack_id: Uuid,
    profile_id: Option<Uuid>,
    options: BTreeMap<String, serde_json::Value>,
    prev_deferred_start: bool,
    parsed: &ParsedHealth,
    mark_installed_now: bool,
) -> LabResult<()> {
    let deferred_start = match parsed.state {
        HealthState::NotInstalled => false,
        _ => prev_deferred_start && !parsed.deferred_cleared,
    };
    let summary = if deferred_start && parsed.state == HealthState::Installed && !parsed.healthy {
        Some(
            parsed
                .summary
                .clone()
                .unwrap_or_else(|| "Installed · starts on next boot".to_owned()),
        )
    } else {
        parsed.summary.clone()
    };
    let now = db::now();
    store::upsert_machine_pack(
        db,
        &UpsertMachinePack {
            machine_id,
            pack_id,
            profile_id,
            state: parsed.state,
            healthy: parsed.healthy,
            deferred_start,
            version: parsed.version.clone(),
            summary,
            health: parsed.structured.clone(),
            options,
            installed_at: (mark_installed_now && parsed.state == HealthState::Installed)
                .then_some(now),
            checked_at: Some(now),
        },
    )
    .await
}

/// Post-install settling loop: polls `health_check` every `interval` (default 5s) up to
/// `wait_secs` (default 90s) until `state == Installed && (healthy || deferred_start)`.
#[expect(
    clippy::too_many_arguments,
    reason = "settling loop takes provider, machine, manifest, params, and wait budget"
)]
pub async fn settle_post_install(
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    manifest: &PackManifest,
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
    deferred_start: bool,
    wait_secs: u32,
    interval: Duration,
    scrub: &Scrub,
    cancellation: Option<&CancellationToken>,
) -> LabResult<ParsedHealth> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(wait_secs));
    let mut last_result: Option<ParsedHealth> = None;

    loop {
        if let Some(tok) = cancellation
            && tok.is_cancelled()
        {
            return Err(LabError::conflict("Operation was cancelled", None));
        }

        match probe_once(
            provider,
            machine,
            manifest,
            params,
            options,
            scrub,
            cancellation.cloned(),
        )
        .await
        {
            Ok(parsed) => {
                let settled =
                    parsed.state == HealthState::Installed && (parsed.healthy || deferred_start);
                if settled || Instant::now() >= deadline {
                    return Ok(parsed);
                }
                last_result = Some(parsed);
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    return match last_result {
                        Some(prev) => Ok(prev),
                        None => Err(e),
                    };
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(last_result.unwrap_or(ParsedHealth {
                state: HealthState::Installed,
                healthy: false,
                version: None,
                summary: Some("Install completed; health check did not settle in time.".to_owned()),
                deferred_cleared: false,
                structured: None,
            }));
        }
        let sleep_for = interval.min(remaining);
        if let Some(tok) = cancellation {
            tokio::select! {
                () = tok.cancelled() => return Err(LabError::conflict("Operation was cancelled", None)),
                () = tokio::time::sleep(sleep_for) => {}
            }
        } else {
            tokio::time::sleep(sleep_for).await;
        }
    }
}

/// Restore `machine_packs` from `snapshot_meta.packs_snapshot_json` after a revert, and if the
/// machine is running, re-run `health_check` best-effort for packs with `health.on_revert = true`.
pub async fn after_revert(
    st: &AppState,
    provider: &Arc<dyn Provider>,
    machine_id: Uuid,
    snap_name: &str,
    machine_is_running: bool,
) -> LabResult<()> {
    let recorded = db::snapshot_packs(&st.db, machine_id, snap_name).await?;
    store::restore_packs_from_snapshot(&st.db, machine_id, snap_name, recorded).await?;

    if !machine_is_running {
        return Ok(());
    }
    let Some(machine) = db::get_machine(&st.db, machine_id).await? else {
        return Ok(());
    };
    let installed = store::list_machine_packs(&st.db, machine_id).await?;
    let scrub = super::scrub::all_secrets(st, Some(machine_id)).await;
    for mp in installed {
        let Ok(Some(pack)) = store::get_pack(&st.db, mp.pack_id).await else {
            continue;
        };
        if !pack.manifest.health.on_revert {
            continue;
        }
        if pack
            .manifest
            .os
            .get(machine.os)
            .and_then(|o| o.health_check.as_ref())
            .is_none()
        {
            continue;
        }
        let (params, options_env) = super::jobs::resolve_env_for_existing(st, &pack, &mp).await;
        if let Ok(parsed) = probe_once(
            provider,
            &machine,
            &pack.manifest,
            &params,
            &options_env,
            &scrub,
            None,
        )
        .await
        {
            let _ = persist_health(
                &st.db,
                machine_id,
                mp.pack_id,
                mp.profile_id,
                mp.options.clone(),
                mp.deferred_start,
                &parsed,
                false,
            )
            .await;
        }
    }
    Ok(())
}

/// Clear `deferred_start` on machine boot/reboot and run throttled `health.on_boot` checks
/// (best-effort, throttled to once per 30s per machine).
pub async fn after_boot(st: &AppState, provider: &Arc<dyn Provider>, machine_id: Uuid) {
    let _ = store::clear_deferred_start_for_machine(&st.db, machine_id).await;

    let should_check = {
        let mut guard = crate::lock_unpoison(&LAST_BOOT_CHECK);
        let now = Instant::now();
        match guard.get(&machine_id) {
            Some(prev) if now.duration_since(*prev) < ON_BOOT_THROTTLE => false,
            _ => {
                guard.insert(machine_id, now);
                true
            }
        }
    };
    if !should_check {
        return;
    }

    let Ok(Some(machine)) = db::get_machine(&st.db, machine_id).await else {
        return;
    };
    if machine.state != MachineState::Running {
        return;
    }
    let Ok(installed) = store::list_machine_packs(&st.db, machine_id).await else {
        return;
    };
    let scrub = super::scrub::all_secrets(st, Some(machine_id)).await;
    let mut updated_any = false;
    for mp in installed {
        let Ok(Some(pack)) = store::get_pack(&st.db, mp.pack_id).await else {
            continue;
        };
        if !pack.manifest.health.on_boot {
            continue;
        }
        if pack
            .manifest
            .os
            .get(machine.os)
            .and_then(|o| o.health_check.as_ref())
            .is_none()
        {
            continue;
        }
        let (params, options_env) = super::jobs::resolve_env_for_existing(st, &pack, &mp).await;
        if let Ok(parsed) = probe_once(
            provider,
            &machine,
            &pack.manifest,
            &params,
            &options_env,
            &scrub,
            None,
        )
        .await
            && persist_health(
                &st.db,
                machine_id,
                mp.pack_id,
                mp.profile_id,
                mp.options.clone(),
                false,
                &parsed,
                false,
            )
            .await
            .is_ok()
        {
            updated_any = true;
        }
    }
    if updated_any {
        let _ = crate::services::machines::emit_machine(st, machine_id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier1_and_tier2_health_parsing() {
        let scrub = Scrub::from_values(vec!["TOPSECRET-TOKEN".into()]);

        // Tier 1 exit codes
        let r0 = parse_health_result(0, None, "All good", "", &scrub).unwrap();
        assert_eq!(r0.state, HealthState::Installed);
        assert!(r0.healthy);

        let r1 = parse_health_result(1, None, "Service stopped", "", &scrub).unwrap();
        assert_eq!(r1.state, HealthState::Installed);
        assert!(!r1.healthy);

        let r2 = parse_health_result(2, None, "Degraded mode", "", &scrub).unwrap();
        assert_eq!(r2.state, HealthState::Degraded);
        assert!(!r2.healthy);

        let r3 = parse_health_result(3, None, "Not found", "", &scrub).unwrap();
        assert_eq!(r3.state, HealthState::NotInstalled);
        assert!(!r3.healthy);

        // Other exit code -> check error with scrubbed output
        let err =
            parse_health_result(42, None, "", "crashed with TOPSECRET-TOKEN", &scrub).unwrap_err();
        assert!(!err.to_string().contains("TOPSECRET-TOKEN"));
        assert!(err.to_string().contains("<redacted>"));

        // Tier 2 from $LAB_RESULT_FILE preferred over stdout noise + scrubbed
        let file_json = r#"{
            "state": "installed",
            "healthy": true,
            "version": "2.18.1",
            "summary": "Running for TOPSECRET-TOKEN",
            "deferred_cleared": true,
            "checks": [
                { "name": "Service", "status": "ok", "detail": "token TOPSECRET-TOKEN" }
            ]
        }"#;
        let t2 = parse_health_result(0, Some(file_json), "#< CLIXML\n<Objs/>", "", &scrub).unwrap();
        assert_eq!(t2.state, HealthState::Installed);
        assert!(t2.healthy);
        assert!(t2.deferred_cleared);
        assert_eq!(t2.version.as_deref(), Some("2.18.1"));
        assert_eq!(t2.summary.as_deref(), Some("Running for <redacted>"));
        let st = t2.structured.unwrap();
        assert_eq!(st.checks[0].detail.as_deref(), Some("token <redacted>"));

        // Tier 2 stdout fallback when $LAB_RESULT_FILE is absent
        let stdout_json =
            "#< CLIXML\n{\"state\":\"degraded\",\"healthy\":false,\"summary\":\"warn\"}";
        let fb = parse_health_result(2, None, stdout_json, "", &scrub).unwrap();
        assert_eq!(fb.state, HealthState::Degraded);
        assert!(!fb.healthy);
        assert_eq!(fb.summary.as_deref(), Some("warn"));
    }
}
