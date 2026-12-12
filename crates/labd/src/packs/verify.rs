//! Out-of-band verifier Runbook execution (`POST /api/machines/{id}/verify-runbook`).
//!
//! Acquires an `RAII` agent input lock via [`crate::services::hitl::HitlManager::acquire_verifier_lock`]
//! so no agent keystrokes or pointer events can race the verifier, executes an admin-authored
//! Runbook Script via [`GuestScriptRunner`], parses and scrubs the structured `$LAB_RESULT_FILE`
//! verdict, and releases the input lock automatically even on error or cancellation.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use lab_core::{
    LabError, LabResult, MachineState, OsFamily, PackShell, json_value_to_env_string,
    validate_bound_params,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::os_label;
use super::runner::{GuestScriptRunner, ScriptRunSpec};
use super::scrub::all_secrets;
use super::store;
use crate::auth::CurrentUser;
use crate::services::machines::{audit, load_usable, node_for_machine};
use crate::services::trajectory::{NewTrajectoryEvent, actor_label, append_event};
use crate::state::AppState;

/// Default verifier Runbook execution timeout in seconds.
const DEFAULT_VERIFY_TIMEOUT_SECS: u32 = 120;
/// Minimum allowed timeout override in seconds.
const MIN_VERIFY_TIMEOUT_SECS: u32 = 5;
/// Maximum allowed timeout override in seconds.
const MAX_VERIFY_TIMEOUT_SECS: u32 = 600;
/// Maximum raw byte size accepted for `$LAB_RESULT_FILE` JSON verdicts (64 KiB).
const MAX_VERIFIER_RESULT_BYTES: usize = 64 * 1024;

/// Request body for `POST /api/machines/{id}/verify-runbook`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerifyRunbookRequest {
    /// Slug of the admin-authored Runbook Script to execute as an out-of-band verifier.
    pub runbook_slug: String,
    /// Optional non-secret runtime parameters matching the Runbook's `params` schema.
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    /// Optional execution timeout override in seconds (`5..=600`).
    #[serde(default)]
    pub timeout_secs: Option<u32>,
}

/// Structured verdict returned by `POST /api/machines/{id}/verify-runbook`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VerifyRunbookResponse {
    /// Target machine identifier.
    pub machine_id: Uuid,
    /// Executed Runbook slug.
    pub runbook_slug: String,
    /// Overall verification verdict (`exit_code == 0` and structured `passed`/`healthy`/`ok` not `false`).
    pub passed: bool,
    /// Guest process exit code.
    pub exit_code: i32,
    /// Parsed and secret-scrubbed `$LAB_RESULT_FILE` JSON object, if written by the Runbook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Secret-scrubbed standard output.
    pub stdout: String,
    /// Secret-scrubbed standard error.
    pub stderr: String,
    /// Whether `stdout` or `stderr` was truncated by the runner cap.
    pub truncated: bool,
    /// Wall-clock duration of the verifier run in milliseconds.
    pub duration_ms: u64,
}

fn resolve_shell(hook_shell: Option<PackShell>, os: OsFamily) -> PackShell {
    hook_shell.unwrap_or(match os {
        OsFamily::Windows => PackShell::Powershell,
        OsFamily::Linux | OsFamily::MacOs => PackShell::Sh,
    })
}

fn evaluate_verdict(exit_code: i32, result: Option<&serde_json::Value>) -> bool {
    if exit_code != 0 {
        return false;
    }
    if let Some(val) = result {
        for key in ["passed", "healthy", "ok"] {
            if let Some(b) = val.get(key).and_then(serde_json::Value::as_bool) {
                return b;
            }
        }
    }
    true
}

/// Execute an out-of-band verifier Runbook on `machine_id` while locking agent input via an `RAII`
/// guard, returning the scrubbed `$LAB_RESULT_FILE` structured verdict.
///
/// # Errors
///
/// Returns an error if the slug or parameters are invalid, the machine is not running, is
/// imported, is already paused/locked, the Runbook is not found or unsupported on the machine's OS,
/// or guest execution fails.
pub async fn verify_runbook(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    req: &VerifyRunbookRequest,
) -> LabResult<VerifyRunbookResponse> {
    let slug = req.runbook_slug.trim();
    if slug.is_empty() {
        return Err(LabError::invalid(
            "runbook_slug must not be empty",
            Some("Specify the slug of an admin-authored Runbook Script."),
        )
        .on_field("runbook_slug"));
    }

    let m = load_usable(st, user, machine_id).await?;
    if m.imported {
        return Err(LabError::forbidden(
            format!(
                "{} is an imported machine, so verifier Runbooks are not allowed",
                m.name
            ),
            Some("Only Testlab-created machines support out-of-band verifier Runbooks."),
        ));
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("Machine must be running ({} is not running)", m.name),
            Some("Start the machine first."),
        ));
    }
    let rb = store::get_runbook_by_slug(&st.db, slug)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Runbook '{slug}'")))?;
    let hook = rb.manifest.os.get(m.os).ok_or_else(|| {
        LabError::invalid(
            format!(
                "runbook '{}' is not supported on {}",
                rb.slug,
                os_label(m.os)
            ),
            None,
        )
    })?;

    let decrypted_secrets = store::open_runbook_secrets(&st.db, &st.secrets, rb.id).await?;
    let secrets_present: BTreeSet<String> = decrypted_secrets.keys().cloned().collect();
    validate_bound_params(
        &rb.manifest.params,
        &req.params,
        &secrets_present,
        &BTreeMap::new(),
        Some(m.os),
        true,
    )?;

    // Ensure any restart-persisted HITL pause is loaded before trying to take the verifier lock.
    let _ = st.hitl.is_paused_checked(&st.db, m.id).await?;
    // RAII lock: blocks concurrent agent input and always releases on return, error, or cancel.
    let lock_guard = st.hitl.acquire_verifier_lock(m.id)?;

    let mut scrub = all_secrets(st, Some(m.id)).await;
    let mut env_params = BTreeMap::new();
    for def in &rb.manifest.params {
        if !def.os_only.is_empty() && !def.os_only.contains(&m.os) {
            continue;
        }
        if let Some(plain) = decrypted_secrets.get(&def.key) {
            if !plain.is_empty() {
                scrub.push(plain.clone());
                env_params.insert(def.key.clone(), plain.clone());
            }
            continue;
        }
        if let Some(val) = req.params.get(&def.key) {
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

    let timeout_secs = req
        .timeout_secs
        .or(hook.timeout_secs)
        .unwrap_or(DEFAULT_VERIFY_TIMEOUT_SECS)
        .clamp(MIN_VERIFY_TIMEOUT_SECS, MAX_VERIFY_TIMEOUT_SECS);
    let shell = resolve_shell(hook.shell, m.os);

    let provider = node_for_machine(st, &m).await?.provider();
    let runner = GuestScriptRunner::new(&provider);
    let started = Instant::now();
    let run_res = runner
        .run(
            &ScriptRunSpec {
                backend_ref: m.backend_ref.clone(),
                os: m.os,
                shell,
                slug: rb.slug.clone(),
                hook_name: format!("verify-{}", rb.slug),
                script: hook.script.clone(),
                params: env_params,
                options: BTreeMap::new(),
                artifact: None,
                timeout: Duration::from_secs(u64::from(timeout_secs)),
                tee_to_log_dir: false,
                want_result_file: true,
                want_bundle_dir: false,
                cancellation: Some(st.shutdown.clone()),
            },
            &scrub,
        )
        .await;

    let out = match run_res {
        Ok(out) => {
            if let Some(ref od) = out.out_dir {
                runner.cleanup_dir(&m.backend_ref, m.os, od).await;
            }
            out
        }
        Err(err) => {
            drop(lock_guard);
            let scrubbed = scrub.err(err);
            let _ = append_event(
                st,
                NewTrajectoryEvent {
                    machine_id: m.id,
                    actor: actor_label(user),
                    tool: "verify_runbook".into(),
                    intent: Some(format!("Verify runbook '{}'", rb.slug)),
                    args_redacted: serde_json::json!({ "runbook_slug": rb.slug }),
                    settled: None,
                    changed_ratio: None,
                    pre_hash: None,
                    post_hash: None,
                    error: Some(scrubbed.to_string()),
                },
            )
            .await;
            return Err(scrubbed);
        }
    };

    // Release the agent input lock as soon as guest verification and cleanup finish.
    drop(lock_guard);

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let parsed_result = match out
        .result_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) if raw.len() > MAX_VERIFIER_RESULT_BYTES => {
            return Err(LabError::backend(
                format!(
                    "Verifier runbook '{}' wrote a result file larger than {} KiB",
                    rb.slug,
                    MAX_VERIFIER_RESULT_BYTES / 1024
                ),
                Some("Keep $LAB_RESULT_FILE compact structured JSON under 64 KiB."),
            ));
        }
        Some(raw) => {
            let mut val: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
                scrub.err(LabError::backend(
                    format!(
                        "Verifier runbook '{}' wrote invalid JSON to $LAB_RESULT_FILE: {e}",
                        rb.slug
                    ),
                    Some("Ensure the verifier writes valid UTF-8 JSON to $LAB_RESULT_FILE."),
                ))
            })?;
            scrub.json_value(&mut val);
            Some(val)
        }
        None => None,
    };

    let passed = evaluate_verdict(out.exit_code, parsed_result.as_ref());

    if let Err(e) = audit(
        st,
        user,
        "machine.verify_runbook",
        &m,
        serde_json::json!({
            "runbook_id": rb.id,
            "runbook_slug": rb.slug,
            "passed": passed,
            "exit_code": out.exit_code,
            "duration_ms": duration_ms,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, runbook = %rb.slug, "verify_runbook audit failed");
    }

    let _ = append_event(
        st,
        NewTrajectoryEvent {
            machine_id: m.id,
            actor: actor_label(user),
            tool: "verify_runbook".into(),
            intent: Some(format!("Verify runbook '{}'", rb.slug)),
            args_redacted: serde_json::json!({
                "runbook_slug": rb.slug,
                "passed": passed,
                "exit_code": out.exit_code,
            }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: (!passed)
                .then(|| format!("Verifier '{}' failed (exit {})", rb.slug, out.exit_code)),
        },
    )
    .await;

    Ok(VerifyRunbookResponse {
        machine_id: m.id,
        runbook_slug: rb.slug,
        passed,
        exit_code: out.exit_code,
        result: parsed_result,
        stdout: out.stdout,
        stderr: out.stderr,
        truncated: out.truncated,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_verdict_checks_exit_code_and_structured_flags() {
        assert!(evaluate_verdict(0, None));
        assert!(!evaluate_verdict(1, None));
        assert!(evaluate_verdict(
            0,
            Some(&serde_json::json!({"passed": true}))
        ));
        assert!(!evaluate_verdict(
            0,
            Some(&serde_json::json!({"passed": false}))
        ));
        assert!(!evaluate_verdict(
            1,
            Some(&serde_json::json!({"passed": true}))
        ));
        assert!(!evaluate_verdict(
            0,
            Some(&serde_json::json!({"healthy": false}))
        ));
        assert!(evaluate_verdict(0, Some(&serde_json::json!({"ok": true}))));
        assert!(evaluate_verdict(
            0,
            Some(&serde_json::json!({"score": 1.0}))
        ));
    }

    #[tokio::test]
    async fn verify_runbook_locks_input_scrubs_secrets_and_releases_on_error() {
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::http::StatusCode;
        use lab_core::{ExecOutput, PackSource, RunbookManifest};
        use serde_json::json;

        use crate::packs::store::insert_runbook;
        use crate::services::hitl::test_helpers::{ALICE, create_ready, post};
        use crate::test_support::test_app;

        let app = test_app().await;
        let m = create_ready(&app, ALICE, "verify-vm").await;
        let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

        // Create a verifier runbook with a secret parameter so we verify scrubbing too.
        let manifest = RunbookManifest::from_toml(
            r#"
schema_version = 1
slug = "check-checkout"
name = "Check Checkout"
description = "Out-of-band verifier"
version = "1.0.0"
category = "verify"

[[params]]
key = "db_secret"
label = "DB Secret"
kind = "secret"
required = true

[os.linux]
script = "echo check"
timeout_secs = 30
"#,
        )
        .unwrap();
        let mut secrets = BTreeMap::new();
        secrets.insert("db_secret".into(), "TopSecretVerifierKey".into());
        insert_runbook(
            &app.state.db,
            &app.state.secrets,
            &manifest,
            PackSource::Ui,
            &secrets,
        )
        .await
        .unwrap();

        // Intercept guest exec: assert input lock is held during script execution and populate
        // `$LAB_RESULT_FILE` in `provider.guest_files`.
        let saw_locked = Arc::new(AtomicBool::new(false));
        let saw_locked_clone = saw_locked.clone();
        let hitl = app.state.hitl.clone();
        let provider = app.provider.clone();
        *app.provider.exec_handler.lock().unwrap() =
            Some(Arc::new(move |_program: &str, args: &[String]| {
                if hitl.is_verifier_locked(mid) && hitl.is_paused(mid).is_some() {
                    saw_locked_clone.store(true, Ordering::SeqCst);
                }
                // Detect the main runbook invocation command which exports LAB_RESULT_FILE.
                let joined = args.join(" ");
                if let Some(pos) = joined.find("/var/tmp/testlab-out-") {
                    let rest = &joined[pos..];
                    let dir = rest
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '/' && c != '-')
                        .next()
                        .unwrap();
                    let result_path = format!("{dir}/result.json");
                    provider.guest_files.lock().unwrap().insert(
                        result_path,
                        br#"{"passed":true,"score":1.0,"note":"checked with TopSecretVerifierKey"}"#
                            .to_vec(),
                    );
                }
                Some(ExecOutput {
                    exit_code: 0,
                    stdout: "ok TopSecretVerifierKey\n".into(),
                    stderr: String::new(),
                })
            }));

        // 1. Run verifier runbook: succeeds, held lock during execution, scrubbed secret, released lock.
        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/verify-runbook"),
            ALICE,
            json!({ "runbook_slug": "check-checkout" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(saw_locked.load(Ordering::SeqCst));
        assert!(!app.state.hitl.is_verifier_locked(mid));
        assert_eq!(app.state.hitl.is_paused(mid), None);
        assert_eq!(body["passed"], true);
        assert_eq!(body["exit_code"], 0);
        assert_eq!(body["result"]["score"], 1.0);
        assert!(!body.to_string().contains("TopSecretVerifierKey"));
        assert!(
            body["result"]["note"]
                .as_str()
                .unwrap()
                .contains("<redacted>")
        );

        // 2. When exec fails, RAII lock MUST still be released cleanly.
        *app.provider.fail_method.lock().unwrap() =
            Some(("exec".into(), "guest disconnected".into()));
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/verify-runbook"),
            ALICE,
            json!({ "runbook_slug": "check-checkout" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(!app.state.hitl.is_verifier_locked(mid));
        assert_eq!(app.state.hitl.is_paused(mid), None);

        // 3. When machine is HITL-paused, verify-runbook returns 409 Conflict.
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/request"),
            ALICE,
            json!({ "reason": "operator inspecting" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/verify-runbook"),
            ALICE,
            json!({ "runbook_slug": "check-checkout" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["message"].as_str().unwrap().contains("hitl_paused"));
    }
}
