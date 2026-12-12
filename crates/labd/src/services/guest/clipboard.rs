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
pub(crate) const MAX_CLIPBOARD_BYTES: usize = 65_536;

/// Marker prefix printed by clipboard `get` scripts before the Base64 UTF-8 payload.
pub(crate) const CLIPBOARD_B64_PREFIX: &str = "TESTLAB_CLIP_B64:";

#[cfg(not(test))]
pub(super) const CLIPBOARD_PASTE_SETTLE_MS: u64 = 50;
#[cfg(test)]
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
}
