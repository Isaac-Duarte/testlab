//! Guest command execution and QEMU guest-agent readiness polling services.

use std::time::Duration;

use lab_core::{
    GuestExecRequest, GuestExecResponse, LabError, LabResult, WaitGuestRequest, WaitGuestResponse,
};
use uuid::Uuid;

use super::{load_running_guest, require_hitl_unpaused, session, truncate_utf8};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Default guest exec timeout when `timeout_secs` is omitted.
const DEFAULT_TIMEOUT_SECS: u32 = 60;
const MIN_TIMEOUT_SECS: u32 = 1;
const MAX_TIMEOUT_SECS: u32 = 600;

/// Maximum UTF-8 bytes returned for each of `stdout` and `stderr` in [`GuestExecResponse`].
pub const MAX_EXEC_OUTPUT_BYTES: usize = 256 * 1024;

const AUDIT_COMMAND_PREVIEW_CHARS: usize = 120;

/// Default timeout for `POST /api/machines/{id}/wait-guest` when omitted.
const DEFAULT_WAIT_GUEST_TIMEOUT_SECS: u32 = 120;

#[cfg(not(any(test, feature = "test-support")))]
const WAIT_GUEST_POLL_MS: u64 = 1000;
#[cfg(any(test, feature = "test-support"))]
const WAIT_GUEST_POLL_MS: u64 = 5;

#[cfg(not(any(test, feature = "test-support")))]
const WAIT_GUEST_REBOOT_DROP_MS: u64 = 25_000;
#[cfg(any(test, feature = "test-support"))]
const WAIT_GUEST_REBOOT_DROP_MS: u64 = 100;

/// Suffix appended by `lab-libvirt`'s QGA runner when QEMU itself truncated output.
const QGA_TRUNCATED_MARKER: &str = "[output truncated by the guest agent]";

/// Sensitive parameter keywords whose values are redacted in audit command previews.
const SECRET_KEYS: &[&str] = &[
    "pass", "pwd", "secret", "token", "key", "auth", "cred", "code", "cookie", "bearer",
];

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEYS.iter().any(|needle| lower.contains(needle))
}

/// Produce a short, single-line, redacted command preview for the audit log.
pub(crate) fn preview_command(command: &str, args: &[String], shell: bool) -> String {
    let raw = if shell || args.is_empty() {
        command.to_owned()
    } else {
        format!("{command} {}", args.join(" "))
    };
    let mut parts: Vec<String> = Vec::new();
    let mut redact_next = false;
    for tok in raw.split_whitespace() {
        if redact_next {
            parts.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        if let Some((k, _v)) = tok.split_once('=')
            && is_secret_key(k)
        {
            parts.push(format!("{k}=[REDACTED]"));
            continue;
        }
        if tok.starts_with('-') && is_secret_key(tok.trim_start_matches('-')) {
            parts.push(tok.to_owned());
            redact_next = true;
            continue;
        }
        parts.push(tok.to_owned());
    }
    let joined = parts.join(" ");
    if joined.chars().count() <= AUDIT_COMMAND_PREVIEW_CHARS {
        return joined;
    }
    let prefix: String = joined.chars().take(AUDIT_COMMAND_PREVIEW_CHARS).collect();
    format!("{prefix}…")
}

/// Validate and execute a command inside a running guest via QGA or its interactive desktop.
pub(crate) async fn exec_command(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestExecRequest,
) -> LabResult<GuestExecResponse> {
    if req.command.trim().is_empty() {
        return Err(LabError::invalid("Command must not be empty", None).on_field("command"));
    }
    let is_shell = req.shell.is_shell();
    if is_shell && !req.args.is_empty() {
        return Err(LabError::invalid(
            "Do not pass `args` when `shell` is enabled",
            Some("Include arguments inside `command`, or set `shell` to false."),
        )
        .on_field("args"));
    }
    let timeout_secs = req.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::invalid(
            format!("timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"),
            None,
        )
        .on_field("timeout_secs"));
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let resolved_shell = req.shell.resolve(m.os)?;
    let provider = node_for_machine(st, &m).await?.provider();
    let scrub = crate::packs::scrub::all_secrets(st, Some(m.id)).await;

    let out = match session::run_guest_command(
        st,
        &m,
        provider.as_ref(),
        &req.command,
        &req.args,
        resolved_shell,
        req.interactive,
        Duration::from_secs(u64::from(timeout_secs)),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            let explained = crate::guest::explain_no_agent(st, &m, e).await;
            return Err(scrub.err(explained));
        }
    };

    let resp = build_scrubbed_exec_response(&out, &scrub);

    audit(
        st,
        user,
        "machine.exec",
        &m,
        serde_json::json!({
            "command": preview_command(&req.command, &req.args, is_shell),
            "shell": resolved_shell.map_or("direct", lab_core::ExecShell::as_str),
            "interactive": req.interactive,
            "exit_code": resp.exit_code,
            "truncated": resp.truncated,
        }),
    )
    .await?;

    Ok(resp)
}

fn build_scrubbed_exec_response(
    out: &lab_core::ExecOutput,
    scrub: &crate::packs::scrub::Scrub,
) -> GuestExecResponse {
    let qga_truncated =
        out.stdout.ends_with(QGA_TRUNCATED_MARKER) || out.stderr.ends_with(QGA_TRUNCATED_MARKER);
    let (stdout, out_trunc) = truncate_utf8(scrub.text(&out.stdout), MAX_EXEC_OUTPUT_BYTES);
    let (stderr, err_trunc) = truncate_utf8(scrub.text(&out.stderr), MAX_EXEC_OUTPUT_BYTES);
    let truncated = qga_truncated || out_trunc || err_trunc;
    GuestExecResponse {
        exit_code: out.exit_code,
        stdout,
        stderr,
        truncated,
    }
}

/// Poll `guest-ping` until the running machine's QEMU guest agent responds or the timeout elapses.
pub(crate) async fn wait_guest(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &WaitGuestRequest,
) -> LabResult<WaitGuestResponse> {
    let timeout_secs = req.timeout_secs.unwrap_or(DEFAULT_WAIT_GUEST_TIMEOUT_SECS);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::invalid(
            format!("timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"),
            None,
        )
        .on_field("timeout_secs"));
    }

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(u64::from(timeout_secs));
    let poll = Duration::from_millis(WAIT_GUEST_POLL_MS);

    let guest = provider.require_guest()?;
    if req.wait_for_reboot {
        let drop_deadline =
            deadline.min(started + Duration::from_millis(WAIT_GUEST_REBOOT_DROP_MS));
        loop {
            if !guest.guest_ping(&m.backend_ref).await? {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= drop_deadline {
                break;
            }
            tokio::time::sleep(poll.min(drop_deadline.saturating_duration_since(now))).await;
        }
    }

    loop {
        if guest.guest_ping(&m.backend_ref).await? {
            return Ok(WaitGuestResponse {
                ready: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_command_redacts_secrets_and_truncates() {
        assert_eq!(
            preview_command(
                "curl",
                &[
                    "-H".into(),
                    "Authorization=BearerSecret".into(),
                    "--password".into(),
                    "hunter2".into(),
                    "https://example.com".into(),
                ],
                false
            ),
            "curl -H Authorization=[REDACTED] --password [REDACTED] https://example.com"
        );
        assert_eq!(
            preview_command("TOKEN=abc123 ./install.sh -d mycode", &[], true),
            "TOKEN=[REDACTED] ./install.sh -d mycode"
        );
        let long = "echo ".to_owned() + &"a".repeat(200);
        let preview = preview_command(&long, &[], true);
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), AUDIT_COMMAND_PREVIEW_CHARS + 1);
    }

    #[test]
    fn exec_response_scrubs_secrets_from_stdout_stderr_and_errors() {
        let scrub = crate::packs::scrub::Scrub::from_values(vec![
            "SuperSecretGuestPassword!".into(),
            "PACK_API_TOKEN_987654".into(),
        ]);
        let resp = build_scrubbed_exec_response(
            &lab_core::ExecOutput {
                exit_code: 0,
                stdout: "token=PACK_API_TOKEN_987654 ok\n".into(),
                stderr: "auth failed for SuperSecretGuestPassword!\n".into(),
            },
            &scrub,
        );
        assert!(!resp.stdout.contains("PACK_API_TOKEN_987654"));
        assert!(resp.stdout.contains("<redacted>"));
        assert!(!resp.stderr.contains("SuperSecretGuestPassword!"));
        assert!(resp.stderr.contains("<redacted>"));

        let err = scrub.err(LabError::backend(
            "failed with PACK_API_TOKEN_987654",
            Some("check SuperSecretGuestPassword!"),
        ));
        assert!(!err.to_string().contains("PACK_API_TOKEN_987654"));
        assert!(!err.hint().unwrap().contains("SuperSecretGuestPassword!"));
    }
}
