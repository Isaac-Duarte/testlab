//! Vault-backed server-side secret typing (`POST /api/machines/{id}/type-secret`).
//!
//! Resolves an explicit allowlisted secret reference (`pack:<slug>/<key>` or `runbook:<slug>/<key>`)
//! from admin-managed sealed secrets (`pack_profile_secrets` or `runbook_secrets`), atomically
//! pauses all active browser and headless `.guac` recordings on the target machine via
//! [`crate::console::ActiveConsoles::pause_recordings`], injects the secret over the virtual
//! keyboard using `Provider::send_key_sequence`, and records only redacted metadata (`secret_ref`,
//! never plaintext or secret length).

use std::time::Duration;

use lab_core::keymap::{self, code as keycode};
use lab_core::{GuestTypeSecretRequest, KeyChordStep, LabError, LabResult, ParamKind};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::auth::CurrentUser;
use crate::db::DbExt;
use crate::packs::store;
use crate::services::guest::load_running_guest;
use crate::services::machines::{audit, node_for_machine};
use crate::services::trajectory::{NewTrajectoryEvent, actor_label, append_event};
use crate::state::AppState;

/// Default inter-key delay in milliseconds for secret typing.
#[cfg(not(test))]
const SECRET_KEY_DELAY_MS: u32 = 30;
#[cfg(test)]
const SECRET_KEY_DELAY_MS: u32 = 0;

/// Brief settle window kept under the recording pause guard after keystrokes finish so `guacd`
/// flushes any echoed frame before recording resumes.
#[cfg(not(test))]
const POST_TYPE_PAUSE_SETTLE: Duration = Duration::from_millis(120);
#[cfg(test)]
const POST_TYPE_PAUSE_SETTLE: Duration = Duration::ZERO;

/// Response body for `POST /api/machines/{id}/type-secret`.
///
/// Intentionally omits plaintext, key counts, and secret length so nothing about the secret
/// leaks to callers (ADR-0006).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TypeSecretResponse {
    /// Always `true` when the secret was injected into the guest keyboard.
    pub typed: bool,
    /// Echo of the logical secret reference (never the secret value).
    pub secret_ref: String,
    /// Whether `Enter` was sent after the secret.
    pub submit_enter: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedSecretRef<'a> {
    /// `pack:<pack_slug>/<param_key>`: secret from the pack profile bound to this machine.
    Pack {
        pack_slug: &'a str,
        param_key: &'a str,
    },
    /// `runbook:<runbook_slug>/<param_key>`: secret from an admin-managed runbook script.
    Runbook {
        runbook_slug: &'a str,
        param_key: &'a str,
    },
}

fn is_valid_ref_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_secret_ref(raw: &str) -> LabResult<ParsedSecretRef<'_>> {
    let trimmed = raw.trim();
    let Some((namespace, rest)) = trimmed.split_once(':') else {
        return Err(LabError::invalid(
            "secret_ref must start with 'pack:' or 'runbook:'",
            Some("Use 'pack:<pack_slug>/<param_key>' or 'runbook:<runbook_slug>/<param_key>'."),
        )
        .on_field("secret_ref"));
    };
    if !matches!(namespace, "pack" | "runbook") {
        return Err(LabError::forbidden(
            "secret_ref namespace is not allowed",
            Some(
                "Only admin-managed 'pack:<slug>/<key>' and 'runbook:<slug>/<key>' secrets can be typed.",
            ),
        ));
    }
    let Some((slug, key)) = rest.split_once('/') else {
        return Err(LabError::invalid(
            "secret_ref must have the form '<namespace>:<slug>/<param_key>'",
            Some("Example: 'pack:my-app/api_password' or 'runbook:login/password'."),
        )
        .on_field("secret_ref"));
    };
    if !is_valid_ref_segment(slug) || !is_valid_ref_segment(key) {
        return Err(LabError::invalid(
            "secret_ref contains invalid characters",
            Some("Use only ASCII letters, digits, '-', '_', and '.' in slug and key names."),
        )
        .on_field("secret_ref"));
    }
    match namespace {
        "pack" => Ok(ParsedSecretRef::Pack {
            pack_slug: slug,
            param_key: key,
        }),
        "runbook" => Ok(ParsedSecretRef::Runbook {
            runbook_slug: slug,
            param_key: key,
        }),
        _ => unreachable!(),
    }
}

/// Resolve and decrypt an allowlisted secret for `machine_id`, enforcing manifest `ParamKind::Secret`
/// and machine-binding scope checks.
async fn resolve_secret_plaintext(
    st: &AppState,
    machine_id: Uuid,
    machine_os: lab_core::OsFamily,
    secret_ref: &str,
) -> LabResult<Zeroizing<String>> {
    let parsed = parse_secret_ref(secret_ref)?;
    let plain = match parsed {
        ParsedSecretRef::Pack {
            pack_slug,
            param_key,
        } => {
            let pack = store::get_pack_by_slug(&st.db, pack_slug)
                .await?
                .ok_or_else(|| LabError::not_found(format!("Secret reference '{secret_ref}'")))?;
            let is_declared_secret = pack
                .manifest
                .params
                .iter()
                .any(|p| p.key == param_key && p.kind == ParamKind::Secret);
            if !is_declared_secret {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on pack '{pack_slug}' is not an allowlisted secret"
                    ),
                    Some("Only manifest parameters with kind = \"secret\" may be injected."),
                ));
            }
            // Enforce machine scope: the pack must be bound to this machine with a profile.
            let bound_profile_id: Option<Option<Uuid>> = sqlx::query_scalar(
                "SELECT profile_id FROM machine_packs WHERE machine_id = $1 AND pack_id = $2",
            )
            .bind(machine_id)
            .bind(pack.id)
            .fetch_optional(&st.db)
            .await
            .db()?;
            let Some(Some(profile_id)) = bound_profile_id else {
                return Err(LabError::forbidden(
                    format!(
                        "Pack '{pack_slug}' with a secret profile is not bound to this machine"
                    ),
                    Some(
                        "Attach the pack and profile to this machine before injecting its secrets.",
                    ),
                ));
            };
            store::open_profile_secret(&st.db, &st.secrets, profile_id, param_key).await?
        }
        ParsedSecretRef::Runbook {
            runbook_slug,
            param_key,
        } => {
            let rb = store::get_runbook_by_slug(&st.db, runbook_slug)
                .await?
                .ok_or_else(|| LabError::not_found(format!("Secret reference '{secret_ref}'")))?;
            if rb.manifest.os.get(machine_os).is_none() {
                return Err(LabError::forbidden(
                    format!(
                        "Runbook '{runbook_slug}' is not scoped for this machine's operating system"
                    ),
                    None,
                ));
            }
            let is_declared_secret = rb
                .manifest
                .params
                .iter()
                .any(|p| p.key == param_key && p.kind == ParamKind::Secret);
            if !is_declared_secret {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on runbook '{runbook_slug}' is not an allowlisted secret"
                    ),
                    Some("Only runbook parameters with kind = \"secret\" may be injected."),
                ));
            }
            let mut secrets = store::open_runbook_secrets(&st.db, &st.secrets, rb.id).await?;
            secrets
                .remove(param_key)
                .ok_or_else(|| LabError::not_found(format!("Secret reference '{secret_ref}'")))?
        }
    };

    if plain.is_empty() {
        return Err(LabError::not_found(format!(
            "Secret reference '{secret_ref}'"
        )));
    }
    Ok(Zeroizing::new(plain))
}

/// Inject an admin-managed vault secret into a running guest via the virtual keyboard while
/// atomically pausing every active browser and headless `.guac` recording on the machine.
///
/// # Errors
///
/// Returns an error if the machine is paused for `HITL`, not running, imported, `secret_ref` is
/// invalid or out of scope, the secret cannot be typed as keycodes, or the provider fails.
/// Secret plaintext is never included in errors, logs, responses, audit records, or trajectory rows.
pub async fn type_secret(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    req: &GuestTypeSecretRequest,
) -> LabResult<TypeSecretResponse> {
    let secret_ref = req.secret_ref.trim();
    // Validate syntax upfront before touching machine state.
    let _ = parse_secret_ref(secret_ref)?;

    let m = load_running_guest(st, user, machine_id).await?;
    if st.hitl.is_paused_checked(&st.db, m.id).await?.is_some() {
        st.hitl.require_unpaused(m.id)?;
    }

    let plain = resolve_secret_plaintext(st, m.id, m.os, secret_ref).await?;

    // Map keycode translation errors without ever echoing the offending character/value.
    let chords = keymap::text_to_keycodes(&plain).map_err(|_| {
        LabError::invalid(
            format!(
                "Secret '{secret_ref}' contains characters that cannot be typed via virtual keyboard"
            ),
            Some("Use printable ASCII characters for keyboard-typed vault secrets."),
        )
    })?;
    drop(plain);

    let mut steps: Vec<KeyChordStep> = chords.into_iter().map(KeyChordStep::press).collect();
    if req.submit_enter {
        steps.push(KeyChordStep::press(vec![keycode::ENTER]));
    }

    let provider = node_for_machine(st, &m).await?.provider();

    // RAII guard pauses all active browser + headless `.guac` recordings on `m.id` and resumes
    // them automatically even on error or task cancellation.
    let pause_guard = st.active_consoles.pause_recordings(m.id);
    let send_res = provider
        .send_key_sequence(&m.backend_ref, &steps, SECRET_KEY_DELAY_MS)
        .await;
    if !POST_TYPE_PAUSE_SETTLE.is_zero() {
        tokio::time::sleep(POST_TYPE_PAUSE_SETTLE).await;
    }
    drop(pause_guard);

    if let Err(err) = send_res {
        let _ = append_event(
            st,
            NewTrajectoryEvent {
                machine_id: m.id,
                actor: actor_label(user),
                tool: "guest_type_secret".into(),
                intent: req.intent.clone(),
                args_redacted: serde_json::json!({
                    "secret_ref": secret_ref,
                    "submit_enter": req.submit_enter,
                }),
                settled: None,
                changed_ratio: None,
                pre_hash: None,
                post_hash: None,
                error: Some("Failed to inject secret via virtual keyboard".into()),
            },
        )
        .await;
        return Err(match err {
            LabError::Unsupported { action, hint } => LabError::Unsupported { action, hint },
            _ => LabError::backend(
                "Failed to inject secret via virtual keyboard",
                Some("Ensure the guest is running and accepts virtual keyboard input."),
            ),
        });
    }

    if let Err(e) = audit(
        st,
        user,
        "machine.type_secret",
        &m,
        serde_json::json!({
            "secret_ref": secret_ref,
            "submit_enter": req.submit_enter,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, machine = %m.name, "type_secret audit failed");
    }

    let _ = append_event(
        st,
        NewTrajectoryEvent {
            machine_id: m.id,
            actor: actor_label(user),
            tool: "guest_type_secret".into(),
            intent: req.intent.clone(),
            args_redacted: serde_json::json!({
                "secret_ref": secret_ref,
                "submit_enter": req.submit_enter,
            }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: None,
        },
    )
    .await;

    Ok(TypeSecretResponse {
        typed: true,
        secret_ref: secret_ref.to_owned(),
        submit_enter: req.submit_enter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_ref_parser_enforces_namespace_allowlist_and_syntax() {
        assert_eq!(
            parse_secret_ref("pack:my-app/api_password").unwrap(),
            ParsedSecretRef::Pack {
                pack_slug: "my-app",
                param_key: "api_password",
            }
        );
        assert_eq!(
            parse_secret_ref("runbook:login-check/token.v1").unwrap(),
            ParsedSecretRef::Runbook {
                runbook_slug: "login-check",
                param_key: "token.v1",
            }
        );

        // Disallowed namespaces are rejected with Forbidden.
        for bad_ns in ["env:HOME/x", "file:/etc/passwd", "guest:admin/password"] {
            assert!(
                matches!(parse_secret_ref(bad_ns), Err(LabError::Forbidden { .. })),
                "expected forbidden for {bad_ns}"
            );
        }

        // Malformed / traversal inputs are rejected with Invalid.
        for bad in [
            "",
            "no-colon",
            "pack:missing-slash",
            "pack:/key",
            "pack:slug/",
            "pack:slug/a/b",
            "pack:slug/bad key",
            "pack:../etc/passwd",
        ] {
            assert!(
                matches!(parse_secret_ref(bad), Err(LabError::Invalid { .. })),
                "expected invalid for {bad}"
            );
        }
    }

    #[tokio::test]
    async fn type_secret_pauses_recordings_checks_scope_and_redacts_plaintext() {
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::http::StatusCode;
        use lab_core::{HealthState, PackManifest, PackOsOverrides, PackSource, RunbookManifest};
        use lab_guac::RecordingControl;
        use serde_json::json;

        use crate::packs::store::{
            UpsertMachinePack, insert_pack, insert_profile, insert_runbook, upsert_machine_pack,
        };
        use crate::services::hitl::test_helpers::{ALICE, create_ready, get, post};
        use crate::test_support::test_app;

        let app = test_app().await;
        let m = create_ready(&app, ALICE, "secret-vm").await;
        let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

        let pack_manifest = PackManifest::from_toml(
            r#"
schema_version = 1
slug = "corp-app"
name = "Corp App"
description = "Test pack"
version = "1.0.0"
category = "app"

[[params]]
key = "api_pass"
label = "API Password"
kind = "secret"
required = true

[[params]]
key = "plain_user"
label = "Username"
kind = "string"

[os.linux]
mode = "automatic"
"#,
        )
        .unwrap();
        let pack = insert_pack(&app.state.db, &pack_manifest, PackSource::Ui)
            .await
            .unwrap();
        let secret_plaintext = "S3cr3t!Pass";
        let mut secrets = BTreeMap::new();
        secrets.insert("api_pass".into(), secret_plaintext.into());
        let profile = insert_profile(
            &app.state.db,
            &app.state.secrets,
            pack.id,
            "prod",
            &BTreeMap::new(),
            &secrets,
            &BTreeMap::new(),
            &PackOsOverrides::default(),
        )
        .await
        .unwrap();

        // 1. Rejected with 403 while pack is not bound to this machine.
        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "pack:corp-app/api_pass", "submit_enter": true }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Bind pack + profile to the machine.
        upsert_machine_pack(
            &app.state.db,
            &UpsertMachinePack {
                machine_id: mid,
                pack_id: pack.id,
                profile_id: Some(profile.id),
                state: HealthState::Installed,
                healthy: true,
                deferred_start: false,
                version: Some("1.0.0".into()),
                summary: None,
                health: None,
                options: BTreeMap::new(),
                installed_at: Some(crate::db::now()),
                checked_at: Some(crate::db::now()),
            },
        )
        .await
        .unwrap();

        // 2. Non-secret parameter is rejected with 403.
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "pack:corp-app/plain_user" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // 3. Register active headless recording (with a matching console_recordings row so FK holds)
        // and observe pause state DURING send_key!
        let rec_id = Uuid::new_v4();
        crate::db::insert_recording(
            &app.state.db,
            &lab_core::ConsoleRecording {
                id: rec_id,
                machine_id: mid,
                machine_name: "secret-vm".into(),
                started_by: ALICE.into(),
                started_at: crate::db::now(),
                ended_at: None,
                duration_secs: None,
                size_bytes: 0,
                protocol: lab_core::ConsoleProtocol::Vnc,
                capped: false,
            },
            &crate::api::recordings::recording_file_path(&app.state, rec_id).to_string_lossy(),
        )
        .await
        .unwrap();
        let rec_ctrl = RecordingControl::new();
        let _rec_guard =
            app.state
                .active_consoles
                .register_headless_recording(mid, rec_id, rec_ctrl.clone());
        let saw_paused_during_typing = Arc::new(AtomicBool::new(false));
        let saw_flag = saw_paused_during_typing.clone();
        let ctrl_check = rec_ctrl.clone();
        *app.provider.on_mutate.lock().unwrap() = Some(Arc::new(move |method: &str| {
            if method == "send_key" && ctrl_check.is_paused() {
                saw_flag.store(true, Ordering::SeqCst);
            }
        }));

        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({
                "secret_ref": "pack:corp-app/api_pass",
                "submit_enter": true,
                "intent": "sign in to corporate portal"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["typed"], true);
        assert_eq!(body["secret_ref"], "pack:corp-app/api_pass");
        assert_eq!(body["submit_enter"], true);
        assert!(
            !body.to_string().contains(secret_plaintext),
            "response must never contain secret plaintext"
        );
        // Recording was paused during typing and resumed after!
        assert!(saw_paused_during_typing.load(Ordering::SeqCst));
        assert!(!rec_ctrl.is_paused());

        // Verify keycodes sent = secret_plaintext chars + Enter.
        let sent = app.provider.sent_keys.lock().unwrap().clone();
        let expected_chords = keymap::text_to_keycodes(secret_plaintext).unwrap();
        assert_eq!(sent.len(), expected_chords.len() + 1);
        assert_eq!(sent.last().unwrap().1, vec![keycode::ENTER]);

        // Verify trajectory event has redacted metadata and zero plaintext.
        let (status, traj) = get(&app, &format!("/api/machines/{mid}/trajectory"), ALICE).await;
        assert_eq!(status, StatusCode::OK, "{traj}");
        let traj_str = traj.to_string();
        assert!(traj_str.contains("guest_type_secret"));
        assert!(traj_str.contains("pack:corp-app/api_pass"));
        assert!(!traj_str.contains(secret_plaintext));

        // 4. Runbook secret works for matching OS and is rejected on HITL pause.
        let rb_manifest = RunbookManifest::from_toml(
            r#"
schema_version = 1
slug = "sso-helper"
name = "SSO Helper"
description = "Test runbook"
version = "1.0.0"
category = "auth"

[[params]]
key = "otp_seed"
label = "OTP Seed"
kind = "secret"
required = true

[os.linux]
script = "true"
"#,
        )
        .unwrap();
        let mut rb_secrets = BTreeMap::new();
        rb_secrets.insert("otp_seed".into(), "rbSecret99".into());
        insert_runbook(
            &app.state.db,
            &app.state.secrets,
            &rb_manifest,
            PackSource::Ui,
            &rb_secrets,
        )
        .await
        .unwrap();

        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "runbook:sso-helper/otp_seed" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // 5. While HITL paused, type-secret returns 409 Conflict with "hitl_paused".
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/request"),
            ALICE,
            json!({ "reason": "manual review" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "pack:corp-app/api_pass" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["message"].as_str().unwrap().contains("hitl_paused"));
    }
}
