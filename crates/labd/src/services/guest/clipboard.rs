//! Guest desktop clipboard get/set service (64 KiB cap, zero content logging).

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::keymap::code as keycode;
use lab_core::{
    ClipboardAction, ClipboardRequest, ClipboardResponse, ExecShell, KeyChordStep, LabError,
    LabResult, Machine, OsFamily, Provider,
};
use uuid::Uuid;

use super::{load_running_guest, pause_ms, require_hitl_unpaused, session};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum UTF-8 bytes allowed for guest clipboard get/set (64 KiB).
pub const MAX_CLIPBOARD_BYTES: usize = 65_536;

/// Marker prefix printed by clipboard `get` scripts before the Base64 UTF-8 payload.
pub const CLIPBOARD_B64_PREFIX: &str = "TESTLAB_CLIP_B64:";

#[cfg(not(any(test, feature = "test-support")))]
pub(super) const CLIPBOARD_PASTE_SETTLE_MS: u64 = 50;
#[cfg(any(test, feature = "test-support"))]
pub(super) const CLIPBOARD_PASTE_SETTLE_MS: u64 = 0;

/// Return the OS-appropriate paste keyboard chord (`Cmd+V` on macOS, `Ctrl+V` on Windows/Linux).
#[must_use]
pub(crate) fn paste_chord(os: OsFamily) -> Vec<u32> {
    match os {
        OsFamily::MacOs => vec![keycode::LEFTMETA, keycode::V],
        OsFamily::Windows | OsFamily::Linux => vec![keycode::LEFTCTRL, keycode::V],
    }
}

/// Read the active guest desktop clipboard without auditing (used internally by Unicode paste).
pub(super) async fn get_clipboard_raw(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<String> {
    let (shell, script) = match m.os {
        OsFamily::Windows => (ExecShell::PowerShell, build_windows_clipboard_get_script()),
        OsFamily::Linux => (ExecShell::Sh, build_linux_clipboard_get_script()),
        OsFamily::MacOs => (ExecShell::Sh, build_macos_clipboard_get_script()),
    };

    let out = match session::run_interactive_script(
        st,
        m,
        provider,
        shell,
        &script,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(st, m, e).await),
    };

    if out.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "Clipboard operation failed inside guest (exit {})",
                out.exit_code
            ),
            Some(
                "Ensure the guest desktop is unlocked (call guest_unlock first) and a clipboard utility (wl-clipboard/xclip/xsel on Linux) is available.",
            ),
        ));
    }

    parse_clipboard_get_output(&out.stdout)
}

/// Write UTF-8 text to the active guest desktop clipboard without auditing (zero content logging).
pub(super) async fn set_clipboard_raw(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    text: &str,
) -> LabResult<()> {
    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            build_windows_clipboard_set_script(text),
        ),
        OsFamily::Linux => (ExecShell::Sh, build_linux_clipboard_set_script(text)),
        OsFamily::MacOs => (ExecShell::Sh, build_macos_clipboard_set_script(text)),
    };

    let out = match session::run_interactive_script(
        st,
        m,
        provider,
        shell,
        &script,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(st, m, e).await),
    };

    if out.exit_code != 0 {
        // Never echo clipboard text in error messages; only include safe tool diagnostics.
        return Err(LabError::backend(
            format!(
                "Clipboard operation failed inside guest (exit {})",
                out.exit_code
            ),
            Some(
                "Ensure the guest desktop is unlocked (call guest_unlock first) and a clipboard utility (wl-clipboard/xclip/xsel on Linux) is available.",
            ),
        ));
    }

    Ok(())
}

/// Atomically read the prior guest desktop clipboard and overwrite it with `text` in a single
/// interactive script invocation (zero content logging).
///
/// Returns `Ok(Some(prior))` when prior clipboard text was captured (including `Some("")` for an
/// empty clipboard), or `Ok(None)` when the prior clipboard could not be read — never failing the
/// write when prior clipboard capture is unavailable.
pub(super) async fn swap_clipboard_raw(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    text: &str,
) -> LabResult<Option<String>> {
    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            build_windows_clipboard_swap_script(text),
        ),
        OsFamily::Linux => (ExecShell::Sh, build_linux_clipboard_swap_script(text)),
        OsFamily::MacOs => (ExecShell::Sh, build_macos_clipboard_swap_script(text)),
    };

    let out = match session::run_interactive_script(
        st,
        m,
        provider,
        shell,
        &script,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(st, m, e).await),
    };

    if out.exit_code != 0 {
        // Never echo clipboard text in error messages; only include safe tool diagnostics.
        return Err(LabError::backend(
            format!(
                "Clipboard operation failed inside guest (exit {})",
                out.exit_code
            ),
            Some(
                "Ensure the guest desktop is unlocked (call guest_unlock first) and a clipboard utility (wl-clipboard/xclip/xsel on Linux) is available.",
            ),
        ));
    }

    Ok(parse_clipboard_swap_output(&out.stdout))
}

/// Read or write the active guest desktop clipboard.
///
/// Clipboard text is never logged to audit records, tracing, or error messages.
pub(crate) async fn clipboard(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &ClipboardRequest,
) -> LabResult<ClipboardResponse> {
    match req.action {
        ClipboardAction::Get => {
            if req.paste == Some(true) {
                return Err(LabError::invalid(
                    "`paste` cannot be true when action is `get`",
                    Some("Use action: \"set\" with paste: true to write and paste clipboard text."),
                )
                .on_field("paste"));
            }
            if req.text.is_some() {
                return Err(LabError::invalid(
                    "Do not pass `text` when action is `get`",
                    Some("Remove `text`, or use action: \"set\"."),
                )
                .on_field("text"));
            }
        }
        ClipboardAction::Set => {
            let Some(ref text) = req.text else {
                return Err(LabError::invalid(
                    "`text` is required when action is `set`",
                    Some("Provide UTF-8 text (up to 64 KiB) to write to the clipboard."),
                )
                .on_field("text"));
            };
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err(LabError::invalid(
                    format!("Clipboard text exceeds the {MAX_CLIPBOARD_BYTES}-byte (64 KiB) limit"),
                    None,
                )
                .on_field("text"));
            }
        }
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let (resp_text, text_len, pasted) = match req.action {
        ClipboardAction::Get => {
            let text = get_clipboard_raw(st, &m, provider.as_ref()).await?;
            let len = text.len();
            (Some(text), len, false)
        }
        ClipboardAction::Set => {
            let text = req.text.as_deref().unwrap_or("");
            set_clipboard_raw(st, &m, provider.as_ref(), text).await?;
            let len = text.len();
            let do_paste = req.paste.unwrap_or(false);
            if do_paste {
                pause_ms(CLIPBOARD_PASTE_SETTLE_MS).await;
                let step = KeyChordStep::press(paste_chord(m.os));
                provider
                    .require_cua()?
                    .send_key_sequence(&m.backend_ref, &[step], 0)
                    .await?;
            }
            (None, len, do_paste)
        }
    };

    audit(
        st,
        user,
        "machine.clipboard",
        &m,
        serde_json::json!({
            "action": req.action,
            "text_len": text_len,
            "pasted": pasted,
        }),
    )
    .await?;

    Ok(ClipboardResponse {
        action: req.action,
        text: resp_text,
        pasted,
    })
}

fn build_windows_clipboard_get_script() -> String {
    format!(
        r"$ErrorActionPreference = 'Stop'
$raw = Get-Clipboard -Raw -ErrorAction SilentlyContinue
if ($null -eq $raw) {{ $raw = '' }}
$bytes = [Text.Encoding]::UTF8.GetBytes([string]$raw)
if ($bytes.Length -gt {MAX_CLIPBOARD_BYTES}) {{
    $bytes = $bytes[0..({MAX_CLIPBOARD_BYTES} - 1)]
}}
Write-Output ('{CLIPBOARD_B64_PREFIX}' + [Convert]::ToBase64String($bytes))
"
    )
}

pub(super) fn build_windows_clipboard_set_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r"$ErrorActionPreference = 'Stop'
$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))
if ($text.Length -eq 0) {{
    if ($PSVersionTable.PSVersion.Major -ge 7) {{
        Set-Clipboard -Value ''
    }} else {{
        Add-Type -AssemblyName System.Windows.Forms
        [System.Windows.Forms.Clipboard]::Clear()
    }}
}} else {{
    Set-Clipboard -Value $text
}}
"
    )
}

fn build_linux_clipboard_get_script() -> String {
    format!(
        r#"if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-paste >/dev/null 2>&1; then
  DATA=$(wl-paste -n 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
elif command -v xclip >/dev/null 2>&1; then
  DATA=$(xclip -selection clipboard -out 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
elif command -v xsel >/dev/null 2>&1; then
  DATA=$(xsel --clipboard --output 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
else
  exit 127
fi
printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
"#
    )
}

fn build_linux_clipboard_set_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r#"if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-copy >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | wl-copy >/dev/null 2>&1
elif command -v xclip >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xclip -selection clipboard -in >/dev/null 2>&1
elif command -v xsel >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xsel --clipboard --input >/dev/null 2>&1
else
  exit 127
fi
"#
    )
}

fn build_macos_clipboard_get_script() -> String {
    format!(
        r#"DATA=$(pbpaste 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
"#
    )
}

fn build_macos_clipboard_set_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!("printf '%s' '{b64}' | base64 -D | pbcopy\n")
}

fn build_windows_clipboard_swap_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r"$ErrorActionPreference = 'Stop'
try {{
    $raw = Get-Clipboard -Raw -ErrorAction SilentlyContinue
    if ($null -eq $raw) {{ $raw = '' }}
    $bytes = [Text.Encoding]::UTF8.GetBytes([string]$raw)
    if ($bytes.Length -gt {MAX_CLIPBOARD_BYTES}) {{
        $bytes = $bytes[0..({MAX_CLIPBOARD_BYTES} - 1)]
    }}
    Write-Output ('{CLIPBOARD_B64_PREFIX}' + [Convert]::ToBase64String($bytes))
}} catch {{}}
$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))
if ($text.Length -eq 0) {{
    if ($PSVersionTable.PSVersion.Major -ge 7) {{
        Set-Clipboard -Value ''
    }} else {{
        Add-Type -AssemblyName System.Windows.Forms
        [System.Windows.Forms.Clipboard]::Clear()
    }}
}} else {{
    Set-Clipboard -Value $text
}}
"
    )
}

fn build_linux_clipboard_swap_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r#"if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-paste >/dev/null 2>&1; then
  DATA=$(wl-paste -n 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n') || DATA=''
  printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
elif command -v xclip >/dev/null 2>&1; then
  DATA=$(xclip -selection clipboard -out 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n') || DATA=''
  printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
elif command -v xsel >/dev/null 2>&1; then
  DATA=$(xsel --clipboard --output 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n') || DATA=''
  printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
fi
if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-copy >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | wl-copy >/dev/null 2>&1
elif command -v xclip >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xclip -selection clipboard -in >/dev/null 2>&1
elif command -v xsel >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xsel --clipboard --input >/dev/null 2>&1
else
  exit 127
fi
"#
    )
}

fn build_macos_clipboard_swap_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r#"DATA=$(pbpaste 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n') || DATA=''
printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
printf '%s' '{b64}' | base64 -D | pbcopy
"#
    )
}

fn parse_clipboard_swap_output(stdout: &str) -> Option<String> {
    parse_clipboard_get_output(stdout).ok()
}

fn parse_clipboard_get_output(stdout: &str) -> LabResult<String> {
    let Some(b64) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(CLIPBOARD_B64_PREFIX))
    else {
        return Err(LabError::backend(
            "Guest clipboard read did not return a valid payload",
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    let mut bytes = B64
        .decode(b64)
        .map_err(|_| LabError::backend("Guest clipboard returned invalid base64", None))?;
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        bytes.truncate(MAX_CLIPBOARD_BYTES);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_chord_uses_command_v_on_macos_and_ctrl_v_elsewhere() {
        assert_eq!(
            paste_chord(OsFamily::MacOs),
            vec![keycode::LEFTMETA, keycode::V]
        );
        assert_eq!(
            paste_chord(OsFamily::Windows),
            vec![keycode::LEFTCTRL, keycode::V]
        );
        assert_eq!(
            paste_chord(OsFamily::Linux),
            vec![keycode::LEFTCTRL, keycode::V]
        );
    }

    #[test]
    fn windows_clipboard_set_script_clears_empty_text_without_ps51_null_crash() {
        let script = build_windows_clipboard_set_script("");
        assert!(
            !script.contains("Set-Clipboard -Value $null"),
            "PS 5.1 rejects `Set-Clipboard -Value $null`: {script}"
        );
        assert!(
            script.contains("[System.Windows.Forms.Clipboard]::Clear()"),
            "PS 5.1 empty branch should clear via WinForms Clipboard::Clear(): {script}"
        );
        assert!(
            script.contains("Set-Clipboard -Value ''"),
            "PS 7+ empty branch should use empty string: {script}"
        );
        assert!(
            script.contains("FromBase64String('')"),
            "empty text should encode to empty base64: {script}"
        );

        let non_empty = build_windows_clipboard_set_script("hello");
        assert!(
            non_empty.contains("Set-Clipboard -Value $text"),
            "non-empty branch should still set clipboard value: {non_empty}"
        );
    }

    #[test]
    fn swap_scripts_read_prior_before_writing_for_windows_linux_and_macos() {
        let payload = "café 日本語 🚀";
        let expected_b64 = B64.encode(payload.as_bytes());

        // Windows: reads prior clipboard inside try/catch, emits prefix before Set-Clipboard,
        // never interpolates raw clipboard text, and keeps PS 5.1 empty-clear fallback.
        let win = build_windows_clipboard_swap_script(payload);
        assert!(!win.contains(payload), "must base64-encode payload: {win}");
        assert!(win.contains(&expected_b64));
        let win_read_pos = win.find("Get-Clipboard").expect("Get-Clipboard");
        let win_emit_pos = win
            .find(CLIPBOARD_B64_PREFIX)
            .expect("CLIPBOARD_B64_PREFIX");
        let win_write_pos = win
            .find("Set-Clipboard -Value $text")
            .expect("Set-Clipboard");
        assert!(win_read_pos < win_emit_pos && win_emit_pos < win_write_pos);
        assert!(win.contains("try {") && win.contains("} catch {}"));
        assert!(win.contains("[System.Windows.Forms.Clipboard]::Clear()"));

        // Linux: reads via wl-paste/xclip/xsel without failing on read miss, writes via
        // wl-copy/xclip/xsel (exiting 127 only if no writer exists).
        let lin = build_linux_clipboard_swap_script(payload);
        assert!(!lin.contains(payload));
        assert!(lin.contains(&expected_b64));
        assert!(lin.contains("wl-paste") && lin.contains("wl-copy"));
        assert!(lin.contains("xclip -selection clipboard -out"));
        assert!(lin.contains("xclip -selection clipboard -in"));
        assert!(lin.contains("xsel --clipboard --output"));
        assert!(lin.contains("xsel --clipboard --input"));
        let lin_emit_pos = lin
            .find(CLIPBOARD_B64_PREFIX)
            .expect("CLIPBOARD_B64_PREFIX");
        let lin_write_pos = lin.find("wl-copy").expect("wl-copy");
        assert!(lin_emit_pos < lin_write_pos);
        assert_eq!(lin.matches("exit 127").count(), 1);

        // macOS: pbpaste -> prefix output -> base64 -D | pbcopy.
        let mac = build_macos_clipboard_swap_script(payload);
        assert!(!mac.contains(payload));
        assert!(mac.contains(&expected_b64));
        let mac_read_pos = mac.find("pbpaste").expect("pbpaste");
        let mac_emit_pos = mac
            .find(CLIPBOARD_B64_PREFIX)
            .expect("CLIPBOARD_B64_PREFIX");
        let mac_write_pos = mac.find("pbcopy").expect("pbcopy");
        assert!(mac_read_pos < mac_emit_pos && mac_emit_pos < mac_write_pos);
    }

    #[test]
    fn parse_clipboard_swap_output_handles_unicode_empty_and_unavailable_prior() {
        let unicode = "prior: 日本語 — café 🎉";
        let ok_stdout = format!("noise\n{CLIPBOARD_B64_PREFIX}{}\n", B64.encode(unicode));
        assert_eq!(
            parse_clipboard_swap_output(&ok_stdout),
            Some(unicode.to_owned())
        );

        // Empty prior clipboard emits prefix with empty base64 -> Some("").
        let empty_stdout = format!("{CLIPBOARD_B64_PREFIX}\n");
        assert_eq!(
            parse_clipboard_swap_output(&empty_stdout),
            Some(String::new())
        );

        // Missing prefix (prior read unavailable/failed) -> None without failing swap.
        assert_eq!(parse_clipboard_swap_output(""), None);
        assert_eq!(parse_clipboard_swap_output("unrelated output\n"), None);

        // Corrupt base64 -> None without failing swap.
        assert_eq!(
            parse_clipboard_swap_output(&format!("{CLIPBOARD_B64_PREFIX}!!!not-b64!!!\n")),
            None
        );
    }
}
