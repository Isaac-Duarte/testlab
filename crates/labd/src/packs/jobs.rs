//! Job orchestration for Software Packs and Runbook Scripts:
//! - Automatic `before-<pack_slug>` / `before-run-<slug>` safety snapshots (skip cleanly on `Unsupported`)
//! - Pack install (with post-install health settling & `deferred_start`), uninstall, health check,
//!   Day-2 actions, and `pre_image_generalize` (for `MakeImage`)
//! - Standalone runbook execution with `$LAB_RESULT_FILE` + `$LAB_BUNDLE_DIR` zip capture

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    BakedPackInfo, HealthState, LabError, LabResult, Machine, MachinePackDetail, OsFamily,
    PackMode, PackProfile, PackShell, Provider, RunbookRunResult, RunbookScript, SoftwarePack,
    User, json_value_to_env_string, resolve_install_options, validate_bound_params,
};

use super::artifacts::{ResolvedArtifact, resolve_for_install_with_store};
use super::health::{
    DEFAULT_POST_CHECK_WAIT_SECS, POST_CHECK_INTERVAL, persist_health, probe_once,
    settle_post_install,
};
use super::logs::collect_runbook_bundle;
use super::runner::{GuestScriptRunner, ScriptRunSpec, StagedArtifact};
use super::scrub::all_secrets;
use super::store::{self, UpsertMachinePack};
use super::{
    os_label, pack_safety_snapshot, runbook_bundle_zip, runbook_result_json,
    runbook_safety_snapshot,
};
use crate::db;
use crate::error::internal;
use crate::jobs::JobCtx;
use crate::state::AppState;

const DEFAULT_INSTALL_TIMEOUT_SECS: u32 = 1200;
const DEFAULT_UNINSTALL_TIMEOUT_SECS: u32 = 600;
const DEFAULT_ACTION_TIMEOUT_SECS: u32 = 300;
const DEFAULT_GENERALIZE_TIMEOUT_SECS: u32 = 120;
const DEFAULT_RUNBOOK_TIMEOUT_SECS: u32 = 600;

/// Step labels for a pack installation job.
pub fn install_steps(take_snapshot: bool) -> Vec<String> {
    let mut s = Vec::new();
    if take_snapshot {
        s.push("Taking safety snapshot".to_owned());
    }
    s.push("Preparing pack parameters and artifact".to_owned());
    s.push("Running install script".to_owned());
    s.push("Verifying pack health".to_owned());
    s
}

/// Resolve all parameter env values (`params + defaults + decrypted secrets`) for a pack + optional
/// profile on `os`.
pub async fn resolve_pack_params(
    st: &AppState,
    pack: &SoftwarePack,
    profile: Option<&PackProfile>,
    os: OsFamily,
    require_all: bool,
) -> LabResult<BTreeMap<String, String>> {
    let manifest = &pack.manifest;
    let empty_params = BTreeMap::new();
    let bound_params = profile.map_or(&empty_params, |p| &p.params);
    let decrypted_secrets = match profile {
        Some(p) => store::open_profile_secrets(&st.db, &st.secrets, p.id).await?,
        None => BTreeMap::new(),
    };
    let secrets_present: BTreeSet<String> = decrypted_secrets.keys().cloned().collect();

    validate_bound_params(
        &manifest.params,
        bound_params,
        &secrets_present,
        &BTreeMap::new(),
        Some(os),
        require_all,
    )?;

    let mut env_params = BTreeMap::new();
    for def in &manifest.params {
        if !def.os_only.is_empty() && !def.os_only.contains(&os) {
            continue;
        }
        if let Some(plain) = decrypted_secrets.get(&def.key) {
            if !plain.is_empty() {
                env_params.insert(def.key.clone(), plain.clone());
            }
            continue;
        }
        if let Some(val) = bound_params.get(&def.key) {
            let s = json_value_to_env_string(val);
            if !s.is_empty() {
                env_params.insert(def.key.clone(), s);
            }
        } else if let Some(default_val) = &def.default {
            let s = json_value_to_env_string(default_val);
            if !s.is_empty() {
                env_params.insert(def.key.clone(), s);
            }
        }
    }
    Ok(env_params)
}

/// Best-effort parameter/option env resolution for an existing `MachinePackDetail` (used by
/// health checks, uninstalls, actions, and log scripts).
pub async fn resolve_env_for_existing(
    st: &AppState,
    pack: &SoftwarePack,
    mp: &MachinePackDetail,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let profile = match mp.profile_id {
        Some(pid) => store::get_profile(&st.db, pid).await.ok().flatten(),
        None => None,
    };
    let params = resolve_pack_params(st, pack, profile.as_ref(), mp.os, false)
        .await
        .unwrap_or_default();
    let options = mp
        .options
        .iter()
        .map(|(k, v)| (k.clone(), json_value_to_env_string(v)))
        .collect();
    (params, options)
}

fn resolve_shell(
    hook_shell: Option<PackShell>,
    os_shell: Option<PackShell>,
    os: OsFamily,
) -> PackShell {
    hook_shell.or(os_shell).unwrap_or(match os {
        OsFamily::Windows => PackShell::Powershell,
        OsFamily::Linux | OsFamily::MacOs => PackShell::Sh,
    })
}

/// Take an automatic safety snapshot if it doesn't already exist; skips cleanly on `Unsupported`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal snapshot helper taking explicit job/provider/audit context"
)]
async fn take_safety_snapshot_if_missing(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    by: &User,
    snap_name: &str,
    description: &str,
    audit_extra: serde_json::Value,
) -> LabResult<()> {
    let snaps = provider.require_snapshots()?;
    let existing = snaps
        .snapshots(&machine.backend_ref)
        .await
        .unwrap_or_default();
    if existing.iter().any(|s| s.name == snap_name) {
        ctx.log(format!(
            "Safety snapshot \"{snap_name}\" already exists; keeping original baseline"
        ))
        .await?;
        return Ok(());
    }
    match snaps
        .snapshot(&machine.backend_ref, snap_name, description)
        .await
    {
        Ok(()) => {
            db::record_snapshot(&st.db, machine.id, snap_name, &by.login).await?;
            let mut detail = serde_json::json!({
                "name": machine.name,
                "snapshot": snap_name,
                "automatic": true,
            });
            if let (Some(dst), Some(src)) = (detail.as_object_mut(), audit_extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            let _ = db::audit(
                &st.db,
                Some(by),
                "snapshot.create",
                "machine",
                Some(machine.id.to_string()),
                detail,
            )
            .await;
            ctx.log(format!("Took safety snapshot \"{snap_name}\""))
                .await?;
            Ok(())
        }
        Err(LabError::Unsupported { .. }) => {
            ctx.log(format!(
                "Skipped automatic safety snapshot \"{snap_name}\" (live snapshots are unsupported on this provider)"
            ))
            .await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Input bundle for [`install_pack`].
pub struct InstallPackJob<'a> {
    pub provider: &'a Arc<dyn Provider>,
    pub machine: &'a Machine,
    pub pack: &'a SoftwarePack,
    pub profile: Option<&'a PackProfile>,
    pub options: &'a BTreeMap<String, serde_json::Value>,
    pub by: &'a User,
    pub take_snapshot: bool,
    pub step_base: usize,
    /// Optional override for post-install health poll interval (defaults to 5s).
    pub health_poll_interval: Option<Duration>,
}

/// Execute a software pack installation job end to end.
pub async fn install_pack(
    st: &AppState,
    ctx: &JobCtx,
    req: InstallPackJob<'_>,
) -> LabResult<String> {
    let m = req.machine;
    let pack = req.pack;
    let manifest = &pack.manifest;
    let mut scrub = all_secrets(st, Some(m.id)).await;

    let os_spec = manifest.os.get(m.os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' is not configured for {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        )
    })?;
    let (effective_mode, _) =
        store::effective_mode_and_steps(manifest, req.profile.map(|p| &p.os_overrides), m.os);
    if effective_mode != PackMode::Automatic {
        return Err(LabError::invalid(
            format!(
                "pack '{}' is in '{effective_mode:?}' mode on {}, not automatic",
                pack.slug,
                os_label(m.os)
            ),
            Some("Switch the pack or profile to automatic mode, or use the guided checklist."),
        ));
    }
    let install_hook = os_spec.install.as_ref().ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' has no install hook for {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        )
    })?;

    let (resolved_opts_json, defer_start) =
        resolve_install_options(&manifest.install_options, req.options, m.os)?;
    let resolved_opts_env: BTreeMap<String, String> = resolved_opts_json
        .iter()
        .map(|(k, v)| (k.clone(), json_value_to_env_string(v)))
        .collect();
    let params = resolve_pack_params(st, pack, req.profile, m.os, true)
        .await
        .map_err(|e| scrub.err(e))?;
    for def in &manifest.params {
        if def.effective_scrub()
            && let Some(val) = params.get(&def.key)
        {
            scrub.push(val.clone());
        }
    }

    // Mark `installing` before touching the guest so startup/disconnect recovery knows it's in flight.
    store::upsert_machine_pack(
        &st.db,
        &UpsertMachinePack {
            machine_id: m.id,
            pack_id: pack.id,
            profile_id: req.profile.map(|p| p.id),
            state: HealthState::Installing,
            healthy: false,
            deferred_start: false,
            version: None,
            summary: Some(format!("Installing {}...", pack.name)),
            health: None,
            options: resolved_opts_json.clone(),
            installed_at: None,
            checked_at: None,
        },
    )
    .await?;
    let _ = crate::services::machines::emit_machine(st, m.id).await;

    let outcome = async {
        let mut step = req.step_base;
        if req.take_snapshot {
            ctx.step(step, None).await?;
            let snap_name = pack_safety_snapshot(&pack.slug);
            let desc = format!("Automatic safety snapshot before installing {}", pack.name);
            take_safety_snapshot_if_missing(
                st,
                ctx,
                req.provider,
                m,
                req.by,
                &snap_name,
                &desc,
                serde_json::json!({ "pack_slug": pack.slug }),
            )
            .await?;
            step += 1;
        }

        ctx.step(step, None).await?;
        let artifact: Option<ResolvedArtifact> = if install_hook.needs_artifact {
            let resolved = resolve_for_install_with_store(
                &st.db,
                &st.config.data_dir,
                st.artifacts.as_ref(),
                pack.id,
                manifest,
                req.profile,
                m.os,
                st.config.allow_private_downloads_enabled(),
            )
            .await?;
            if let Some(warn) = &resolved.warning {
                ctx.log(scrub.text(warn)).await?;
            }
            ctx.log(format!("Using installer artifact '{}'", resolved.file_name))
                .await?;
            Some(resolved)
        } else {
            None
        };
        step += 1;

        ctx.step(step, None).await?;
        let shell = resolve_shell(install_hook.shell, os_spec.shell, m.os);
        let timeout = Duration::from_secs(u64::from(
            install_hook
                .timeout_secs
                .unwrap_or(DEFAULT_INSTALL_TIMEOUT_SECS),
        ));
        let runner = GuestScriptRunner::new(req.provider);
        let run_out = runner
            .run(
                &ScriptRunSpec {
                    backend_ref: m.backend_ref.clone(),
                    os: m.os,
                    shell,
                    slug: pack.slug.clone(),
                    hook_name: "install".to_owned(),
                    script: install_hook.script.clone(),
                    params: params.clone(),
                    options: resolved_opts_env.clone(),
                    artifact: artifact.map(|a| StagedArtifact {
                        local_path: a.local_path,
                        file_name: a.file_name,
                        guest_cleanup: a.guest_cleanup,
                    }),
                    timeout,
                    tee_to_log_dir: true,
                    want_result_file: false,
                    want_bundle_dir: false,
                    cancellation: Some(ctx.cancellation().clone()),
                },
                &scrub,
            )
            .await?;

        for line in run_out
            .stdout
            .lines()
            .chain(run_out.stderr.lines())
            .map(str::trim)
            .filter(|l| !l.is_empty())
        {
            ctx.log(line.to_owned()).await?;
        }
        if run_out.exit_code != 0 {
            let detail = if !run_out.stderr.trim().is_empty() {
                run_out.stderr.trim().to_owned()
            } else if !run_out.stdout.trim().is_empty() {
                run_out.stdout.trim().to_owned()
            } else {
                format!("install script exited with code {}", run_out.exit_code)
            };
            return Err(LabError::backend(
                format!(
                    "Installing {} failed (exit {}): {detail}",
                    pack.name, run_out.exit_code
                ),
                Some("Check the job log or collect pack logs for details."),
            ));
        }
        step += 1;

        ctx.step(step, None).await?;
        let summary_msg = if os_spec.health_check.is_some() {
            let wait_secs = install_hook
                .post_check_wait_secs
                .unwrap_or(DEFAULT_POST_CHECK_WAIT_SECS);
            let interval = req.health_poll_interval.unwrap_or(POST_CHECK_INTERVAL);
            let parsed = settle_post_install(
                req.provider,
                m,
                manifest,
                &params,
                &resolved_opts_env,
                defer_start,
                wait_secs,
                interval,
                &scrub,
                Some(ctx.cancellation()),
            )
            .await?;
            persist_health(
                &st.db,
                m.id,
                pack.id,
                req.profile.map(|p| p.id),
                resolved_opts_json.clone(),
                defer_start,
                &parsed,
                true,
            )
            .await?;
            if parsed.state != HealthState::Installed {
                return Err(LabError::backend(
                    format!(
                        "{} install script finished, but health check reported state '{:?}'",
                        pack.name, parsed.state
                    ),
                    Some(
                        "Collect pack logs to diagnose why the software did not appear installed.",
                    ),
                ));
            }
            if defer_start && !parsed.deferred_cleared && !parsed.healthy {
                format!("{} installed (starts on next boot)", pack.name)
            } else if let Some(ver) = &parsed.version {
                format!("{} {ver} installed", pack.name)
            } else {
                format!("{} installed", pack.name)
            }
        } else {
            let now = db::now();
            store::upsert_machine_pack(
                &st.db,
                &UpsertMachinePack {
                    machine_id: m.id,
                    pack_id: pack.id,
                    profile_id: req.profile.map(|p| p.id),
                    state: HealthState::Installed,
                    healthy: !defer_start,
                    deferred_start: defer_start,
                    version: None,
                    summary: Some(if defer_start {
                        "Installed · starts on next boot".to_owned()
                    } else {
                        format!("{} installed.", pack.name)
                    }),
                    health: None,
                    options: resolved_opts_json.clone(),
                    installed_at: Some(now),
                    checked_at: Some(now),
                },
            )
            .await?;
            format!("{} installed", pack.name)
        };
        Ok::<String, LabError>(summary_msg)
    }
    .await;

    match outcome {
        Ok(msg) => {
            let _ = crate::services::machines::emit_machine(st, m.id).await;
            Ok(msg)
        }
        Err(err) => {
            let err = scrub.err(err);
            let _ = store::upsert_machine_pack(
                &st.db,
                &UpsertMachinePack {
                    machine_id: m.id,
                    pack_id: pack.id,
                    profile_id: req.profile.map(|p| p.id),
                    state: HealthState::Failed,
                    healthy: false,
                    deferred_start: false,
                    version: None,
                    summary: Some(err.to_string()),
                    health: None,
                    options: resolved_opts_json,
                    installed_at: None,
                    checked_at: Some(db::now()),
                },
            )
            .await;
            let _ = crate::services::machines::emit_machine(st, m.id).await;
            Err(err)
        }
    }
}

/// Execute a pack's `uninstall` hook and verify `not_installed` via `health_check` if defined.
pub async fn uninstall_pack(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    pack: &SoftwarePack,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(machine.id)).await;
    let os_spec = pack.manifest.os.get(machine.os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' is not configured for {}",
                pack.slug,
                os_label(machine.os)
            ),
            None,
        )
    })?;
    let hook = os_spec.uninstall.as_ref().ok_or_else(|| {
        LabError::invalid(
            format!(
                "pack '{}' does not define an uninstall hook for {}",
                pack.slug,
                os_label(machine.os)
            ),
            None,
        )
    })?;

    let existing = store::get_machine_pack(&st.db, machine.id, pack.id).await?;
    let (params, options_env) = match &existing {
        Some(mp) => resolve_env_for_existing(st, pack, mp).await,
        None => (BTreeMap::new(), BTreeMap::new()),
    };

    ctx.update(format!("Uninstalling {}...", pack.name), Some(0.2))
        .await?;
    let shell = resolve_shell(hook.shell, os_spec.shell, machine.os);
    let timeout = Duration::from_secs(u64::from(
        hook.timeout_secs.unwrap_or(DEFAULT_UNINSTALL_TIMEOUT_SECS),
    ));
    let runner = GuestScriptRunner::new(provider);
    let out = runner
        .run(
            &ScriptRunSpec {
                backend_ref: machine.backend_ref.clone(),
                os: machine.os,
                shell,
                slug: pack.slug.clone(),
                hook_name: "uninstall".to_owned(),
                script: hook.script.clone(),
                params: params.clone(),
                options: options_env.clone(),
                artifact: None,
                timeout,
                tee_to_log_dir: true,
                want_result_file: false,
                want_bundle_dir: false,
                cancellation: Some(ctx.cancellation().clone()),
            },
            &scrub,
        )
        .await
        .map_err(|e| scrub.err(e))?;

    for line in out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        ctx.log(line.to_owned()).await?;
    }
    if out.exit_code != 0 {
        return Err(scrub.err(LabError::backend(
            format!(
                "Uninstalling {} failed (exit {}): {}",
                pack.name,
                out.exit_code,
                if !out.stderr.trim().is_empty() {
                    out.stderr.trim()
                } else {
                    out.stdout.trim()
                }
            ),
            Some("Check the job log or collect pack logs for details."),
        )));
    }

    // Verify not_installed via health_check if present.
    ctx.update(format!("Verifying {} removal...", pack.name), Some(0.8))
        .await?;
    let profile_id = existing.as_ref().and_then(|e| e.profile_id);
    if os_spec.health_check.is_some() {
        let parsed = probe_once(
            provider,
            machine,
            &pack.manifest,
            &params,
            &options_env,
            &scrub,
            Some(ctx.cancellation().clone()),
        )
        .await
        .map_err(|e| scrub.err(e))?;
        persist_health(
            &st.db,
            machine.id,
            pack.id,
            profile_id,
            BTreeMap::new(),
            false,
            &parsed,
            false,
        )
        .await?;
        if parsed.state != HealthState::NotInstalled {
            let _ = crate::services::machines::emit_machine(st, machine.id).await;
            return Err(LabError::backend(
                format!(
                    "{} uninstall script succeeded, but health check still reports '{:?}'",
                    pack.name, parsed.state
                ),
                Some("Collect pack logs or inspect the guest VM."),
            ));
        }
    } else {
        store::upsert_machine_pack(
            &st.db,
            &UpsertMachinePack {
                machine_id: machine.id,
                pack_id: pack.id,
                profile_id,
                state: HealthState::NotInstalled,
                healthy: false,
                deferred_start: false,
                version: None,
                summary: Some(format!("{} uninstalled.", pack.name)),
                health: None,
                options: BTreeMap::new(),
                installed_at: None,
                checked_at: Some(db::now()),
            },
        )
        .await?;
    }
    let _ = store::clear_guided_steps(&st.db, machine.id, pack.id).await;
    let _ = crate::services::machines::emit_machine(st, machine.id).await;
    Ok(format!("{} uninstalled", pack.name))
}

/// Run a manual `health_check` (allowed even when `not_installed` to detect manual installs).
pub async fn check_pack_health(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    pack: &SoftwarePack,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(machine.id)).await;
    let existing = store::get_machine_pack(&st.db, machine.id, pack.id).await?;
    let (params, options_env) = match &existing {
        Some(mp) => resolve_env_for_existing(st, pack, mp).await,
        None => (BTreeMap::new(), BTreeMap::new()),
    };

    ctx.update(format!("Checking {} health...", pack.name), Some(0.3))
        .await?;
    let parsed = match probe_once(
        provider,
        machine,
        &pack.manifest,
        &params,
        &options_env,
        &scrub,
        Some(ctx.cancellation().clone()),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            return Err(crate::guest::explain_no_agent(st, machine, scrub.err(e)).await);
        }
    };

    let prev_deferred = existing.as_ref().is_some_and(|e| e.deferred_start);
    let prev_profile = existing.as_ref().and_then(|e| e.profile_id);
    let prev_options = existing
        .as_ref()
        .map(|e| e.options.clone())
        .unwrap_or_default();
    let newly_installed = existing
        .as_ref()
        .is_none_or(|e| e.state == HealthState::NotInstalled)
        && parsed.state == HealthState::Installed;

    persist_health(
        &st.db,
        machine.id,
        pack.id,
        prev_profile,
        prev_options,
        prev_deferred,
        &parsed,
        newly_installed,
    )
    .await?;
    let _ = crate::services::machines::emit_machine(st, machine.id).await;

    let msg = parsed
        .summary
        .unwrap_or_else(|| format!("{} state: {:?}", pack.name, parsed.state));
    ctx.log(msg.clone()).await?;
    Ok(msg)
}

/// Execute one Day-2 custom action on `(machine, pack, action_slug)`.
pub async fn run_pack_action(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    pack: &SoftwarePack,
    action_slug: &str,
    action_params: &BTreeMap<String, serde_json::Value>,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(machine.id)).await;
    let action = pack
        .manifest
        .actions
        .iter()
        .find(|a| a.slug == action_slug)
        .ok_or_else(|| {
            LabError::not_found(format!("Action '{action_slug}' on pack '{}'", pack.slug))
        })?;
    let hook = action.os.get(machine.os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "action '{}' is not supported on {}",
                action.slug,
                os_label(machine.os)
            ),
            None,
        )
    })?;
    let existing = store::get_machine_pack(&st.db, machine.id, pack.id).await?;
    if action.requires_installed
        && !existing
            .as_ref()
            .is_some_and(|e| matches!(e.state, HealthState::Installed | HealthState::Degraded))
    {
        return Err(LabError::conflict(
            format!(
                "Pack '{}' must be installed on {} to run '{}'",
                pack.name, machine.name, action.label
            ),
            Some("Install the pack first."),
        ));
    }

    validate_bound_params(
        &action.params,
        action_params,
        &BTreeSet::new(),
        &BTreeMap::new(),
        Some(machine.os),
        true,
    )?;

    let (mut params, options_env) = match &existing {
        Some(mp) => resolve_env_for_existing(st, pack, mp).await,
        None => (BTreeMap::new(), BTreeMap::new()),
    };
    for def in &action.params {
        if let Some(val) = action_params.get(&def.key) {
            params.insert(def.key.clone(), json_value_to_env_string(val));
        } else if let Some(default_val) = &def.default {
            params.insert(def.key.clone(), json_value_to_env_string(default_val));
        }
    }

    ctx.update(format!("Running '{}'...", action.label), Some(0.2))
        .await?;
    let os_shell = pack.manifest.os.get(machine.os).and_then(|s| s.shell);
    let shell = resolve_shell(hook.shell, os_shell, machine.os);
    let timeout = Duration::from_secs(u64::from(
        hook.timeout_secs.unwrap_or(DEFAULT_ACTION_TIMEOUT_SECS),
    ));
    let runner = GuestScriptRunner::new(provider);
    let out = runner
        .run(
            &ScriptRunSpec {
                backend_ref: machine.backend_ref.clone(),
                os: machine.os,
                shell,
                slug: pack.slug.clone(),
                hook_name: format!("action-{}", action.slug),
                script: hook.script.clone(),
                params: params.clone(),
                options: options_env.clone(),
                artifact: None,
                timeout,
                tee_to_log_dir: true,
                want_result_file: false,
                want_bundle_dir: false,
                cancellation: Some(ctx.cancellation().clone()),
            },
            &scrub,
        )
        .await
        .map_err(|e| scrub.err(e))?;

    for line in out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        ctx.log(line.to_owned()).await?;
    }
    if out.exit_code != 0 {
        return Err(scrub.err(LabError::backend(
            format!(
                "Action '{}' failed (exit {}): {}",
                action.label,
                out.exit_code,
                if !out.stderr.trim().is_empty() {
                    out.stderr.trim()
                } else {
                    out.stdout.trim()
                }
            ),
            None,
        )));
    }

    if action.recheck_health
        && pack
            .manifest
            .os
            .get(machine.os)
            .and_then(|s| s.health_check.as_ref())
            .is_some()
    {
        ctx.update(format!("Rechecking {} health...", pack.name), Some(0.8))
            .await?;
        let parsed = probe_once(
            provider,
            machine,
            &pack.manifest,
            &params,
            &options_env,
            &scrub,
            Some(ctx.cancellation().clone()),
        )
        .await
        .map_err(|e| scrub.err(e))?;
        let prev_deferred = existing.as_ref().is_some_and(|e| e.deferred_start);
        let prev_profile = existing.as_ref().and_then(|e| e.profile_id);
        let prev_options = existing
            .as_ref()
            .map(|e| e.options.clone())
            .unwrap_or_default();
        persist_health(
            &st.db,
            machine.id,
            pack.id,
            prev_profile,
            prev_options,
            prev_deferred,
            &parsed,
            false,
        )
        .await?;
        let _ = crate::services::machines::emit_machine(st, machine.id).await;
    }

    Ok(format!("Ran '{}' on {}", action.label, machine.name))
}

/// Run `pre_image_generalize` for every installed pack on `machine` inside `MakeImage`'s
/// `before-base-image` safety snapshot, returning the [`BakedPackInfo`] list to persist on
/// `images.baked_packs_json` (§9.6).
pub async fn run_pre_image_generalize(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    was_running: bool,
) -> LabResult<Vec<BakedPackInfo>> {
    let installed = store::list_machine_packs(&st.db, machine.id).await?;
    let active: Vec<MachinePackDetail> = installed
        .into_iter()
        .filter(|mp| matches!(mp.state, HealthState::Installed | HealthState::Degraded))
        .collect();
    if active.is_empty() {
        return Ok(Vec::new());
    }

    let scrub = all_secrets(st, Some(machine.id)).await;
    let runner = GuestScriptRunner::new(provider);
    let mut baked = Vec::with_capacity(active.len());

    for mp in active {
        let Some(pack) = store::get_pack(&st.db, mp.pack_id).await? else {
            continue;
        };
        let os_spec = pack.manifest.os.get(machine.os);
        let mut ready_for_clones = if machine.os == OsFamily::Windows && mp.deferred_start {
            was_running
        } else {
            false
        };

        if let Some(gen_hook) = os_spec.and_then(|s| s.pre_image_generalize.as_ref()) {
            ctx.log(format!(
                "Running pre-image generalization for pack '{}'...",
                pack.name
            ))
            .await?;
            let (params, options_env) = resolve_env_for_existing(st, &pack, &mp).await;
            let shell = resolve_shell(gen_hook.shell, os_spec.and_then(|s| s.shell), machine.os);
            let timeout = Duration::from_secs(u64::from(
                gen_hook
                    .timeout_secs
                    .unwrap_or(DEFAULT_GENERALIZE_TIMEOUT_SECS),
            ));
            let out = runner
                .run(
                    &ScriptRunSpec {
                        backend_ref: machine.backend_ref.clone(),
                        os: machine.os,
                        shell,
                        slug: pack.slug.clone(),
                        hook_name: "pre-image-generalize".to_owned(),
                        script: gen_hook.script.clone(),
                        params,
                        options: options_env,
                        artifact: None,
                        timeout,
                        tee_to_log_dir: false,
                        want_result_file: true,
                        want_bundle_dir: false,
                        cancellation: Some(ctx.cancellation().clone()),
                    },
                    &scrub,
                )
                .await
                .map_err(|e| scrub.err(e))?;

            for line in out
                .stdout
                .lines()
                .chain(out.stderr.lines())
                .map(str::trim)
                .filter(|l| !l.is_empty())
            {
                ctx.log(line.to_owned()).await?;
            }
            if out.exit_code != 0 {
                return Err(scrub.err(LabError::backend(
                    format!(
                        "Pre-image generalization for pack '{}' failed (exit {}): {}",
                        pack.name,
                        out.exit_code,
                        if !out.stderr.trim().is_empty() {
                            out.stderr.trim()
                        } else {
                            out.stdout.trim()
                        }
                    ),
                    Some("Fix the pack's pre_image_generalize hook and try MakeImage again."),
                )));
            }
            // Running `pre_image_generalize` successfully marks the pack ready for clones unless
            // `$LAB_RESULT_FILE` explicitly overrides `ready_for_clones`.
            ready_for_clones = true;
            if let Some(raw) = out.result_file.as_deref()
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
            {
                if let Some(rdy) = val
                    .get("ready_for_clones")
                    .and_then(serde_json::Value::as_bool)
                {
                    ready_for_clones = rdy;
                }
                if let Some(summary) = val.get("summary").and_then(serde_json::Value::as_str) {
                    ctx.log(scrub.text(summary)).await?;
                }
            }
        }

        baked.push(BakedPackInfo {
            pack_id: pack.id,
            pack_slug: pack.slug,
            profile_id: mp.profile_id,
            version: mp.version,
            ready_for_clones,
        });
    }

    Ok(baked)
}

/// Execute a standalone Runbook Script on `machine` via [`GuestScriptRunner`].
pub async fn run_runbook(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    machine: &Machine,
    runbook: &RunbookScript,
    runtime_params: &BTreeMap<String, serde_json::Value>,
    by: &User,
) -> LabResult<String> {
    let mut scrub = all_secrets(st, Some(machine.id)).await;
    let manifest = &runbook.manifest;
    let hook = manifest.os.get(machine.os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "runbook '{}' is not supported on {}",
                runbook.slug,
                os_label(machine.os)
            ),
            None,
        )
    })?;

    let decrypted_secrets = store::open_runbook_secrets(&st.db, &st.secrets, runbook.id).await?;
    let secrets_present: BTreeSet<String> = decrypted_secrets.keys().cloned().collect();
    validate_bound_params(
        &manifest.params,
        runtime_params,
        &secrets_present,
        &BTreeMap::new(),
        Some(machine.os),
        true,
    )?;

    let mut env_params = BTreeMap::new();
    for def in &manifest.params {
        if !def.os_only.is_empty() && !def.os_only.contains(&machine.os) {
            continue;
        }
        if let Some(plain) = decrypted_secrets.get(&def.key) {
            if !plain.is_empty() {
                scrub.push(plain.clone());
                env_params.insert(def.key.clone(), plain.clone());
            }
            continue;
        }
        if let Some(val) = runtime_params.get(&def.key) {
            let s = json_value_to_env_string(val);
            if !s.is_empty() {
                if def.effective_scrub() {
                    scrub.push(s.clone());
                }
                env_params.insert(def.key.clone(), s);
            }
        } else if let Some(default_val) = &def.default {
            let s = json_value_to_env_string(default_val);
            if !s.is_empty() {
                env_params.insert(def.key.clone(), s);
            }
        }
    }

    if manifest.safety_snapshot {
        let snap_name = runbook_safety_snapshot(&runbook.slug);
        let desc = format!(
            "Automatic safety snapshot before running runbook {}",
            runbook.name
        );
        take_safety_snapshot_if_missing(
            st,
            ctx,
            provider,
            machine,
            by,
            &snap_name,
            &desc,
            serde_json::json!({ "runbook_slug": runbook.slug }),
        )
        .await?;
    }

    ctx.update(format!("Running runbook '{}'...", runbook.name), Some(0.25))
        .await?;
    let shell = resolve_shell(hook.shell, None, machine.os);
    let timeout = Duration::from_secs(u64::from(
        hook.timeout_secs.unwrap_or(DEFAULT_RUNBOOK_TIMEOUT_SECS),
    ));
    let runner = GuestScriptRunner::new(provider);
    let out = runner
        .run(
            &ScriptRunSpec {
                backend_ref: machine.backend_ref.clone(),
                os: machine.os,
                shell,
                slug: runbook.slug.clone(),
                hook_name: format!("runbook-{}", runbook.slug),
                script: hook.script.clone(),
                params: env_params,
                options: BTreeMap::new(),
                artifact: None,
                timeout,
                tee_to_log_dir: false,
                want_result_file: true,
                want_bundle_dir: manifest.collect_bundle,
                cancellation: Some(ctx.cancellation().clone()),
            },
            &scrub,
        )
        .await
        .map_err(|e| scrub.err(e))?;

    for line in out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        ctx.log(line.to_owned()).await?;
    }

    let parsed_result = out.result_file.as_deref().and_then(|raw| {
        let mut val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
        scrub.json_value(&mut val);
        Some(val)
    });

    let mut bundle_url = None;
    let mut bundle_size_bytes = None;
    if manifest.collect_bundle
        && let Some(ref bdir) = out.bundle_dir
    {
        let zip_path = runbook_bundle_zip(&st.config.data_dir, machine.id, ctx.id());
        let captured =
            collect_runbook_bundle(provider, machine, &runbook.slug, bdir, &zip_path, &scrub).await;
        if let Some(ref od) = out.out_dir {
            runner
                .cleanup_dir(&machine.backend_ref, machine.os, od)
                .await;
        }
        if let Ok(Some(sz)) = captured {
            bundle_url = Some(format!(
                "/api/machines/{}/runbooks/bundles/{}",
                machine.id,
                ctx.id()
            ));
            bundle_size_bytes = Some(sz);
        }
    } else if let Some(ref od) = out.out_dir {
        runner
            .cleanup_dir(&machine.backend_ref, machine.os, od)
            .await;
    }

    let run_result = RunbookRunResult {
        job_id: ctx.id(),
        exit_code: out.exit_code,
        stdout: out.stdout.clone(),
        stderr: out.stderr.clone(),
        truncated: out.truncated,
        result: parsed_result,
        bundle_url,
        bundle_size_bytes,
    };
    let result_path = runbook_result_json(&st.config.data_dir, machine.id, ctx.id());
    if let Some(parent) = result_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let encoded = serde_json::to_vec_pretty(&run_result).map_err(internal)?;
    let _ = tokio::fs::write(&result_path, encoded).await;

    if out.exit_code != 0 {
        return Err(scrub.err(LabError::backend(
            format!(
                "Runbook '{}' failed (exit {}): {}",
                runbook.name,
                out.exit_code,
                if !out.stderr.trim().is_empty() {
                    out.stderr.trim()
                } else {
                    out.stdout.trim()
                }
            ),
            None,
        )));
    }
    Ok(format!(
        "Runbook '{}' completed on {}",
        runbook.name, machine.name
    ))
}

/// Validate a pack/profile entry in `CreateMachineRequest.packs` upfront before queueing VM creation.
pub fn validate_pack_ready_for_create(
    pack: &SoftwarePack,
    profile: Option<&PackProfile>,
    os: OsFamily,
    options: &BTreeMap<String, serde_json::Value>,
    has_artifact: bool,
) -> LabResult<PackMode> {
    let manifest = &pack.manifest;
    let Some(os_spec) = manifest.os.get(os) else {
        return Err(LabError::invalid(
            format!("pack '{}' does not support {}", pack.slug, os_label(os)),
            None,
        ));
    };
    let (mode, _) = store::effective_mode_and_steps(manifest, profile.map(|p| &p.os_overrides), os);
    if mode == PackMode::Off {
        return Err(LabError::invalid(
            format!("pack '{}' is disabled for {}", pack.slug, os_label(os)),
            None,
        ));
    }
    resolve_install_options(&manifest.install_options, options, os)?;
    if mode == PackMode::Automatic
        && let Some(install) = &os_spec.install
        && install.needs_artifact
    {
        let art_spec = os_spec.artifact.clone().unwrap_or_default();
        let ov = profile.and_then(|p| p.os_overrides.get(os));
        let source = ov
            .and_then(|o| o.artifact_source)
            .unwrap_or(art_spec.default_source);
        let url = ov
            .and_then(|o| o.download_url.as_ref())
            .or(art_spec.default_url.as_ref());
        match source {
            lab_core::ArtifactSource::None => {
                return Err(LabError::invalid(
                    format!(
                        "pack '{}' requires an artifact on {} but artifact source is 'none'",
                        pack.slug,
                        os_label(os)
                    ),
                    None,
                ));
            }
            lab_core::ArtifactSource::Upload if !has_artifact => {
                return Err(LabError::invalid(
                    format!(
                        "pack '{}' requires an uploaded artifact for {}",
                        pack.slug,
                        os_label(os)
                    ),
                    Some("Upload the installer artifact before creating machines with this pack."),
                ));
            }
            lab_core::ArtifactSource::Download if url.is_none() && !has_artifact => {
                return Err(LabError::invalid(
                    format!(
                        "pack '{}' has no download URL configured for {}",
                        pack.slug,
                        os_label(os)
                    ),
                    None,
                ));
            }
            _ => {}
        }
    }
    Ok(mode)
}
