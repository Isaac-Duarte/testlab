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
#[cfg(not(any(test, feature = "test-support")))]
const SECRET_KEY_DELAY_MS: u32 = 30;
#[cfg(any(test, feature = "test-support"))]
const SECRET_KEY_DELAY_MS: u32 = 0;

/// Brief settle window kept under the recording pause guard after keystrokes finish so `guacd`
/// flushes any echoed frame before recording resumes.
#[cfg(not(any(test, feature = "test-support")))]
const POST_TYPE_PAUSE_SETTLE: Duration = Duration::from_millis(120);
#[cfg(any(test, feature = "test-support"))]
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

/// Validate a `secret_ref` string (`pack:<slug>/<key>` or `runbook:<slug>/<key>`) and return its
/// trimmed canonical form.
pub(crate) fn validate_secret_ref(raw: &str) -> LabResult<String> {
    let trimmed = raw.trim();
    let _ = parse_secret_ref(trimmed)?;
    Ok(trimmed.to_owned())
}

/// Resolve and decrypt an allowlisted secret for `machine_id`, enforcing manifest
/// `ParamKind::Secret` + `allow_type_secret == true` and machine/OS scope checks.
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
            let Some(param) = pack.manifest.params.iter().find(|p| p.key == param_key) else {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on pack '{pack_slug}' is not an allowlisted secret"
                    ),
                    Some(
                        "Only manifest parameters with kind = \"secret\" and allow_type_secret = true may be injected.",
                    ),
                ));
            };
            if param.kind != ParamKind::Secret {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on pack '{pack_slug}' is not an allowlisted secret"
                    ),
                    Some(
                        "Only manifest parameters with kind = \"secret\" and allow_type_secret = true may be injected.",
                    ),
                ));
            }
            if !param.allow_type_secret {
                return Err(LabError::forbidden(
                    format!(
                        "Secret '{param_key}' on pack '{pack_slug}' is not opted in for keyboard injection"
                    ),
                    Some(
                        "Set allow_type_secret = true on this secret parameter in the pack manifest to permit type_secret.",
                    ),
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
            let Some(param) = rb.manifest.params.iter().find(|p| p.key == param_key) else {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on runbook '{runbook_slug}' is not an allowlisted secret"
                    ),
                    Some(
                        "Only runbook parameters with kind = \"secret\" and allow_type_secret = true may be injected.",
                    ),
                ));
            };
            if param.kind != ParamKind::Secret {
                return Err(LabError::forbidden(
                    format!(
                        "Parameter '{param_key}' on runbook '{runbook_slug}' is not an allowlisted secret"
                    ),
                    Some(
                        "Only runbook parameters with kind = \"secret\" and allow_type_secret = true may be injected.",
                    ),
                ));
            }
            if !param.allow_type_secret {
                return Err(LabError::forbidden(
                    format!(
                        "Secret '{param_key}' on runbook '{runbook_slug}' is not opted in for keyboard injection"
                    ),
                    Some(
                        "Set allow_type_secret = true on this secret parameter in the runbook manifest to permit type_secret.",
                    ),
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
    // Enforce per-token allowlist BEFORE looking up or decrypting any secret.
    user.check_secret_ref_allowed(secret_ref)?;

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
    let send_res = match provider.require_cua() {
        Ok(cua) => {
            cua.send_key_sequence(&m.backend_ref, &steps, SECRET_KEY_DELAY_MS)
                .await
        }
        Err(e) => Err(e),
    };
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
allow_type_secret = true

[[params]]
key = "vault_only_pass"
label = "Vault-only Password"
kind = "secret"
required = false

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
        secrets.insert("vault_only_pass".into(), "NeverTypeMe!9".into());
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

        // 2. Non-secret parameter and deny-by-default secret (allow_type_secret = false) are
        // both rejected with 403.
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "pack:corp-app/plain_user" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "pack:corp-app/vault_only_pass" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["hint"]
                .as_str()
                .unwrap_or_default()
                .contains("allow_type_secret"),
            "expected actionable allow_type_secret hint: {body}"
        );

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

        // 4. Runbook secret requires allow_type_secret = true (deny-by-default otherwise),
        // works for matching OS when opted in, and is rejected on HITL pause.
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
allow_type_secret = true

[[params]]
key = "admin_token"
label = "Admin Token (not opted in)"
kind = "secret"
required = false

[os.linux]
script = "true"
"#,
        )
        .unwrap();
        let mut rb_secrets = BTreeMap::new();
        rb_secrets.insert("otp_seed".into(), "rbSecret99".into());
        rb_secrets.insert("admin_token".into(), "rbAdminOnly!7".into());
        insert_runbook(
            &app.state.db,
            &app.state.secrets,
            &rb_manifest,
            PackSource::Ui,
            &rb_secrets,
        )
        .await
        .unwrap();

        // Deny-by-default runbook secret is rejected with 403 and hint.
        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/type-secret"),
            ALICE,
            json!({ "secret_ref": "runbook:sso-helper/admin_token" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["hint"]
                .as_str()
                .unwrap_or_default()
                .contains("allow_type_secret"),
            "expected actionable allow_type_secret hint: {body}"
        );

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

    #[tokio::test]
    async fn type_secret_enforces_per_token_allowed_secret_refs_allowlist() {
        use std::collections::BTreeMap;

        use axum::body::Body;
        use axum::http::{Request, StatusCode, header};
        use lab_core::{
            HealthState, PackManifest, PackOsOverrides, PackSource, RunbookManifest, TokenScope,
        };
        use serde_json::{Value, json};
        use tower::ServiceExt as _;

        use crate::auth::CompositeAuth;
        use crate::packs::store::{
            UpsertMachinePack, insert_pack, insert_profile, insert_runbook, upsert_machine_pack,
        };
        use crate::services::hitl::test_helpers::{ALICE, create_ready, get, post};
        use crate::test_support::test_app;

        let app = test_app().await;
        let m = create_ready(&app, ALICE, "token-secret-vm").await;
        let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

        // Seed pack + runbook with both allow_type_secret = true and default false params.
        let pack_manifest = PackManifest::from_toml(
            r#"
schema_version = 1
slug = "app-auth"
name = "App Auth"
description = "Test pack"
version = "1.0.0"
category = "app"

[[params]]
key = "login_pass"
label = "Login Password"
kind = "secret"
required = true
allow_type_secret = true

[[params]]
key = "internal_key"
label = "Internal Key"
kind = "secret"
required = false

[os.linux]
mode = "automatic"
"#,
        )
        .unwrap();
        let pack = insert_pack(&app.state.db, &pack_manifest, PackSource::Ui)
            .await
            .unwrap();
        let mut pack_secrets = BTreeMap::new();
        pack_secrets.insert("login_pass".into(), "PackPass!1".into());
        pack_secrets.insert("internal_key".into(), "InternalOnly!2".into());
        let profile = insert_profile(
            &app.state.db,
            &app.state.secrets,
            pack.id,
            "default",
            &BTreeMap::new(),
            &pack_secrets,
            &BTreeMap::new(),
            &PackOsOverrides::default(),
        )
        .await
        .unwrap();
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

        let rb_manifest = RunbookManifest::from_toml(
            r#"
schema_version = 1
slug = "sso-rb"
name = "SSO Runbook"
description = "Test runbook"
version = "1.0.0"
category = "auth"

[[params]]
key = "totp_pin"
label = "TOTP PIN"
kind = "secret"
required = true
allow_type_secret = true

[os.linux]
script = "true"
"#,
        )
        .unwrap();
        let mut rb_secrets = BTreeMap::new();
        rb_secrets.insert("totp_pin".into(), "RbPin!3".into());
        insert_runbook(
            &app.state.db,
            &app.state.secrets,
            &rb_manifest,
            PackSource::Ui,
            &rb_secrets,
        )
        .await
        .unwrap();

        // 1. Validate POST /api/tokens rejects invalid allowed_secret_refs entries with 400.
        let (s, bad_resp) = post(
            &app,
            "/api/tokens",
            ALICE,
            json!({
                "name": "bad-allowlist",
                "scopes": ["lab:guest"],
                "allowed_secret_refs": ["env:HOME/secret"]
            }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_resp}");

        // 2. Mint three tokens via POST /api/tokens:
        //    (a) unrestricted (allowed_secret_refs omitted -> NULL)
        //    (b) narrowed to ["pack:app-auth/login_pass", "pack:app-auth/internal_key"]
        //    (c) empty allowlist [] (denies all type_secret calls)
        let (s, tok_unrestricted) = post(
            &app,
            "/api/tokens",
            ALICE,
            json!({
                "name": "guest-unrestricted",
                "scopes": ["lab:guest"]
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{tok_unrestricted}");
        assert!(
            tok_unrestricted["token"]
                .get("allowed_secret_refs")
                .is_none()
        );
        let secret_unrestricted = tok_unrestricted["secret"].as_str().unwrap().to_owned();

        let (s, tok_narrow) = post(
            &app,
            "/api/tokens",
            ALICE,
            json!({
                "name": "guest-narrow",
                "scopes": ["lab:guest"],
                "allowed_secret_refs": ["pack:app-auth/login_pass", "pack:app-auth/internal_key"]
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{tok_narrow}");
        assert_eq!(
            tok_narrow["token"]["allowed_secret_refs"],
            json!(["pack:app-auth/login_pass", "pack:app-auth/internal_key"])
        );
        let secret_narrow = tok_narrow["secret"].as_str().unwrap().to_owned();

        let (s, tok_deny_all) = post(
            &app,
            "/api/tokens",
            ALICE,
            json!({
                "name": "guest-deny-all",
                "scopes": ["lab:guest"],
                "allowed_secret_refs": []
            }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{tok_deny_all}");
        assert_eq!(tok_deny_all["token"]["allowed_secret_refs"], json!([]));
        let secret_deny_all = tok_deny_all["secret"].as_str().unwrap().to_owned();

        // Confirm GET /api/tokens round-trips allowed_secret_refs faithfully from PostgreSQL.
        let (s, listed) = get(&app, "/api/tokens", ALICE).await;
        assert_eq!(s, StatusCode::OK);
        let listed_arr = listed.as_array().unwrap();
        let find_tok = |name: &str| {
            listed_arr
                .iter()
                .find(|t| t["name"] == name)
                .expect("token should exist")
        };
        assert!(
            find_tok("guest-unrestricted")
                .get("allowed_secret_refs")
                .is_none()
        );
        assert_eq!(
            find_tok("guest-narrow")["allowed_secret_refs"],
            json!(["pack:app-auth/login_pass", "pack:app-auth/internal_key"])
        );
        assert_eq!(find_tok("guest-deny-all")["allowed_secret_refs"], json!([]));

        // Build a router backed by real CompositeAuth (Bearer token verification) over the same DB/state.
        let bearer_state = crate::state::AppState::try_new(crate::state::Deps {
            config: app.state.config.clone(),
            db: app.state.db.clone(),
            nodes: app.state.nodes.clone(),
            auth: std::sync::Arc::new(CompositeAuth::new(app.state.db.clone(), None)),
            probe: app.state.probe.clone(),
            images: app.state.images.clone(),
            secrets: app.state.secrets.clone(),
        })
        .unwrap();
        let bearer_router = crate::app(bearer_state);

        let bearer_type_secret = |token: &str, secret_ref: &str| {
            let router = bearer_router.clone();
            let uri = format!("/api/machines/{mid}/type-secret");
            let auth_hdr = format!("Bearer {token}");
            let body = json!({ "secret_ref": secret_ref }).to_string();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(&uri)
                    .header(header::AUTHORIZATION, auth_hdr)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap();
                let resp = router.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let v: Value = serde_json::from_slice(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
                (status, v)
            }
        };

        // 3a. Unrestricted token (allowed_secret_refs = None) can inject opted-in pack & runbook
        // secrets, is rejected on allow_type_secret = false, and gets an actionable packs/runbooks
        // hint (never browser "Refresh the page.") on a missing secret_ref.
        let (s, b) = bearer_type_secret(&secret_unrestricted, "pack:app-auth/login_pass").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let (s, b) = bearer_type_secret(&secret_unrestricted, "runbook:sso-rb/totp_pin").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let (s, b) = bearer_type_secret(&secret_unrestricted, "pack:app-auth/internal_key").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
        let (s, b) = bearer_type_secret(&secret_unrestricted, "pack:does-not-exist/secret").await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{b}");
        let missing_hint = b["hint"].as_str().expect("missing secret_ref has hint");
        assert!(
            missing_hint.contains("software packs and runbooks"),
            "{missing_hint}"
        );
        assert!(!missing_hint.contains("Refresh the page"), "{missing_hint}");

        // 3b. Narrowed token allows listed + opted-in ref, rejects unlisted runbook ref with 403,
        // rejects nonexistent unlisted ref with 403 BEFORE lookup (never 404!), and STILL rejects
        // listed ref whose manifest has allow_type_secret = false.
        let (s, b) = bearer_type_secret(&secret_narrow, "pack:app-auth/login_pass").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let (s, b) = bearer_type_secret(&secret_narrow, "runbook:sso-rb/totp_pin").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
        let (s, b) = bearer_type_secret(&secret_narrow, "pack:does-not-exist/secret").await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "unlisted nonexistent secret must fail with 403 before lookup, not 404: {b}"
        );
        let (s, b) = bearer_type_secret(&secret_narrow, "pack:app-auth/internal_key").await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "manifest allow_type_secret = false must still block even if token lists ref: {b}"
        );

        // 3c. Empty allowlist Some([]) denies ALL type_secret calls with 403.
        let (s, b) = bearer_type_secret(&secret_deny_all, "pack:app-auth/login_pass").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}");
        let (s, b) = bearer_type_secret(&secret_deny_all, "runbook:sso-rb/totp_pin").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

        // Ensure TokenScope import is exercised for direct DB helper check as well.
        let alice = crate::db::get_user_by_login(&app.state.db, ALICE)
            .await
            .unwrap()
            .unwrap();
        let (direct_tok, _) = crate::db::create_token_with_secret_allowlist(
            &app.state.db,
            alice.id,
            "direct-check",
            &[TokenScope::Guest],
            None,
            Some(&["runbook:sso-rb/totp_pin".to_owned()]),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            direct_tok.allowed_secret_refs,
            Some(vec!["runbook:sso-rb/totp_pin".to_owned()])
        );
    }
}
