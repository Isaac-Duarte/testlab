//! Server-side graphical desktop unlock service for Windows, Linux, and macOS guests.

use std::time::Duration;

use lab_core::keymap::{self, code as keycode};
use lab_core::{
    KeyChordStep, LabError, LabResult, Machine, MouseInputEvent, MouseStep, OsFamily, Provider,
    UnlockGuestResponse,
};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::input::send_chord_sequence;
use super::{load_running_guest, pause_ms, require_hitl_unpaused};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

#[cfg(not(any(test, feature = "test-support")))]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 800;
#[cfg(any(test, feature = "test-support"))]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 1;

#[cfg(not(any(test, feature = "test-support")))]
const UNLOCK_SHORT_SETTLE_MS: u64 = 300;
#[cfg(any(test, feature = "test-support"))]
const UNLOCK_SHORT_SETTLE_MS: u64 = 1;

#[cfg(not(any(test, feature = "test-support")))]
const UNLOCK_KEY_PACE_MS: u64 = 35;
#[cfg(any(test, feature = "test-support"))]
const UNLOCK_KEY_PACE_MS: u64 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const UNLOCK_POLL_INTERVAL_MS: u64 = 1000;
#[cfg(any(test, feature = "test-support"))]
const UNLOCK_POLL_INTERVAL_MS: u64 = 5;

#[cfg(not(any(test, feature = "test-support")))]
const UNLOCK_POLL_ATTEMPTS: usize = 15;
#[cfg(any(test, feature = "test-support"))]
const UNLOCK_POLL_ATTEMPTS: usize = 3;

#[derive(Debug, Default, PartialEq, Eq)]
struct WindowsSessionState {
    explorer: bool,
    logon_ui: bool,
    disconnected_session_id: Option<String>,
}

impl WindowsSessionState {
    fn is_unlocked(&self) -> bool {
        self.explorer && !self.logon_ui
    }
}

fn parse_windows_probe(stdout: &str) -> Option<WindowsSessionState> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with("EXPLORER=") {
            continue;
        }
        let mut st = WindowsSessionState::default();
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "EXPLORER" => st.explorer = v == "1",
                    "LOGONUI" => st.logon_ui = v == "1",
                    "DISC" if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                        st.disconnected_session_id = Some(v.to_owned());
                    }
                    _ => {}
                }
            }
        }
        return Some(st);
    }
    None
}

async fn probe_windows_session(
    provider: &dyn Provider,
    backend_ref: &str,
    preferred_user: Option<&str>,
) -> Option<WindowsSessionState> {
    let escaped_user = preferred_user.unwrap_or("labadmin").replace('\'', "''");
    let script = format!(
        "$hasExplorer = @(Get-Process -Name explorer -ErrorAction SilentlyContinue).Count -gt 0; \
         $hasLogonUI = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue).Count -gt 0; \
         $discId = ''; \
         try {{ \
             foreach ($line in (& quser.exe 2>$null)) {{ \
                 if ($line -match '^\\s*>?(\\S+)\\s+(?:\\S+\\s+)?(\\d+)\\s+Disc\\b') {{ \
                     $u = $Matches[1]; $sid = $Matches[2]; \
                     if ($u -ieq '{escaped_user}' -or -not $discId) {{ $discId = $sid }} \
                 }} \
             }} \
         }} catch {{}}; \
         Write-Output ('EXPLORER={{0}};LOGONUI={{1}};DISC={{2}}' -f [int]$hasExplorer, [int]$hasLogonUI, $discId)"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    let out = provider
        .as_guest()?
        .exec(
            backend_ref,
            crate::images::golden::POWERSHELL,
            &args,
            Some(Duration::from_secs(15)),
        )
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_windows_probe(&out.stdout))
        .flatten()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LinuxSessionState {
    unlocked: bool,
    locked: bool,
    greeter: bool,
}

fn parse_linux_probe(stdout: &str) -> Option<LinuxSessionState> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with("UNLOCKED=") {
            continue;
        }
        let mut st = LinuxSessionState::default();
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "UNLOCKED" => st.unlocked = v == "1",
                    "LOCKED" => st.locked = v == "1",
                    "GREETER" => st.greeter = v == "1",
                    _ => {}
                }
            }
        }
        return Some(st);
    }
    None
}

async fn probe_linux_session(
    provider: &dyn Provider,
    backend_ref: &str,
) -> Option<LinuxSessionState> {
    let script = "\
unlocked=0; locked=0; greeter=0; \
for sid in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do \
  Type=''; State=''; LockedHint=''; Class=''; \
  for kv in $(loginctl show-session \"$sid\" -p Type -p State -p LockedHint -p Class 2>/dev/null); do \
    case \"$kv\" in \
      Type=*) Type=\"${kv#Type=}\" ;; \
      State=*) State=\"${kv#State=}\" ;; \
      LockedHint=*) LockedHint=\"${kv#LockedHint=}\" ;; \
      Class=*) Class=\"${kv#Class=}\" ;; \
    esac; \
  done; \
  if [ \"$Class\" = \"greeter\" ]; then greeter=1; fi; \
  if [ \"$Class\" = \"user\" ] && { [ \"$Type\" = \"x11\" ] || [ \"$Type\" = \"wayland\" ]; } && [ \"$State\" = \"active\" ]; then \
    if [ \"$LockedHint\" = \"no\" ]; then unlocked=1; else locked=1; fi; \
  fi; \
done; \
printf 'UNLOCKED=%s;LOCKED=%s;GREETER=%s\\n' \"$unlocked\" \"$locked\" \"$greeter\"";
    let args = vec!["-lc".into(), script.into()];
    let out = provider
        .as_guest()?
        .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(15)))
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_linux_probe(&out.stdout))
        .flatten()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MacOsSessionState {
    unlocked: bool,
    locked: bool,
}

fn parse_macos_probe(stdout: &str) -> Option<MacOsSessionState> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with("MACOS_UNLOCKED=") {
            continue;
        }
        let mut st = MacOsSessionState::default();
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "MACOS_UNLOCKED" => st.unlocked = v == "1",
                    "MACOS_LOCKED" => st.locked = v == "1",
                    _ => {}
                }
            }
        }
        return Some(st);
    }
    None
}

async fn probe_macos_session(
    provider: &dyn Provider,
    backend_ref: &str,
) -> Option<MacOsSessionState> {
    let script = "\
locked=0; unlocked=0; \
if pgrep -x ScreenSaverEngine >/dev/null 2>&1; then locked=1; fi; \
if command -v python3 >/dev/null 2>&1; then \
  py_state=$(python3 -c 'import Quartz; d = Quartz.CGSessionCopyCurrentDictionary() or {}; print(1 if d.get(\"CGSSessionScreenIsLocked\") else 0, 1 if d.get(\"kCGSSessionOnConsoleKey\") else 0)' 2>/dev/null || true); \
  case \"$py_state\" in \
    \"1 \"*) locked=1 ;; \
    \"0 1\") unlocked=1 ;; \
  esac; \
elif ioreg -n Root -d1 -a 2>/dev/null | grep -q 'CGSSessionScreenIsLocked'; then \
  locked=1; \
elif pgrep -x Finder >/dev/null 2>&1; then \
  unlocked=1; \
fi; \
if [ \"$locked\" = \"1\" ]; then unlocked=0; fi; \
printf 'MACOS_UNLOCKED=%s;MACOS_LOCKED=%s\\n' \"$unlocked\" \"$locked\"";
    let args = vec!["-lc".into(), script.into()];
    let out = provider
        .as_guest()?
        .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(15)))
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_macos_probe(&out.stdout))
        .flatten()
}

/// Encode a decrypted guest password into virtual keyboard chords without echoing any password
/// characters in error diagnostics.
fn password_to_keycodes_safe(password: &Zeroizing<String>) -> LabResult<Vec<Vec<u32>>> {
    keymap::text_to_keycodes(password.as_str()).map_err(|_| {
        LabError::conflict(
            "Guest password contains a character that can't be typed over the virtual keyboard",
            Some("Unlock the desktop manually in the browser console."),
        )
    })
}

/// Best-effort reattach a disconnected Windows RDP session to the interactive console desktop via
/// `tscon.exe /dest:console`. Returns `true` if a disconnected session was reattached.
///
/// Used by both [`unlock_windows`] and post-takeover `HITL` resume so `guest_ui_tree` works
/// immediately after an operator closes an RDP takeover session.
pub(crate) async fn reattach_windows_console(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> bool {
    let preferred_user = crate::images::store::get_guest(&st.db, &st.secrets, m.id)
        .await
        .ok()
        .flatten()
        .map(|g| g.username);
    let Some(state) =
        probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref()).await
    else {
        return false;
    };
    let Some(sid) = state.disconnected_session_id.as_deref() else {
        return false;
    };
    let args = vec![sid.to_owned(), "/dest:console".into()];
    let Some(guest) = provider.as_guest() else {
        return false;
    };
    match guest
        .exec(
            &m.backend_ref,
            r"C:\Windows\System32\tscon.exe",
            &args,
            Some(Duration::from_secs(15)),
        )
        .await
    {
        Ok(out) if out.exit_code == 0 => {
            pause_ms(UNLOCK_SHORT_SETTLE_MS).await;
            true
        }
        Ok(out) => {
            tracing::warn!(
                machine = %m.id,
                session_id = sid,
                exit_code = out.exit_code,
                "Windows tscon console reattach exited non-zero"
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.id,
                session_id = sid,
                error = %e,
                "Windows tscon console reattach failed"
            );
            false
        }
    }
}

/// Shell snippet that unlocks Linux sessions via `loginctl unlock-sessions` and best-effort
/// wakes X11 DPMS / screensaver so QEMU VNC does not stay stuck on `"Display output is not active."`.
const LINUX_LOGINCTL_UNLOCK_AND_WAKE: &str = "\
loginctl unlock-sessions || exit $?; \
disp=\"${DISPLAY:-:0}\"; \
xauth=\"${XAUTHORITY:-}\"; \
if [ -z \"$xauth\" ]; then \
  for cand in /run/user/*/gdm/Xauthority /home/*/.Xauthority /root/.Xauthority; do \
    if [ -r \"$cand\" ]; then xauth=\"$cand\"; break; fi; \
  done; \
fi; \
if command -v xset >/dev/null 2>&1; then \
  DISPLAY=\"$disp\" XAUTHORITY=\"$xauth\" xset dpms force on >/dev/null 2>&1 || true; \
  DISPLAY=\"$disp\" XAUTHORITY=\"$xauth\" xset s reset >/dev/null 2>&1 || true; \
fi; \
if command -v xdotool >/dev/null 2>&1; then \
  DISPLAY=\"$disp\" XAUTHORITY=\"$xauth\" xdotool key Shift_L >/dev/null 2>&1 || true; \
fi";

/// Best-effort wake a Linux virtual display out of DPMS blanking via a harmless virtual pointer
/// nudge (works on both X11 and Wayland without injecting keyboard events).
async fn wake_linux_virtual_display(provider: &dyn Provider, backend_ref: &str) {
    let wake_step = MouseStep {
        events: vec![MouseInputEvent::AbsMove { x: 16384, y: 16384 }],
        dwell_ms: None,
    };
    if let Some(cua) = provider.as_cua() {
        let _ = cua.send_mouse_sequence(backend_ref, &[wake_step]).await;
    }
}

async fn unlock_windows(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<UnlockGuestResponse> {
    let guest = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await?;
    let preferred_user = guest.as_ref().map(|g| g.username.clone());

    // 1. Check current session state via QGA.
    let initial = probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref()).await;
    if initial
        .as_ref()
        .is_some_and(WindowsSessionState::is_unlocked)
    {
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "Windows console desktop is already signed in and unlocked.".into(),
        });
    }

    // 2. If a disconnected RDP session exists, reattach it straight to the console via tscon.
    if let Some(sid) = initial
        .as_ref()
        .and_then(|s| s.disconnected_session_id.as_deref())
    {
        let args = vec![sid.to_owned(), "/dest:console".into()];
        if let Some(guest) = provider.as_guest()
            && let Ok(out) = guest
                .exec(
                    &m.backend_ref,
                    r"C:\Windows\System32\tscon.exe",
                    &args,
                    Some(Duration::from_secs(15)),
                )
                .await
            && out.exit_code == 0
        {
            tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;
            if probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref())
                .await
                .as_ref()
                .is_some_and(WindowsSessionState::is_unlocked)
            {
                return Ok(UnlockGuestResponse {
                    unlocked: true,
                    method: "tscon".into(),
                    detail: "Reattached disconnected Windows session to the console desktop."
                        .into(),
                });
            }
        }
    }

    // 3. Sign in / unlock via virtual keyboard using the server-side decrypted guest password.
    let Some(guest) = guest.filter(|g| !g.password.is_empty()) else {
        return Err(LabError::conflict(
            format!("{} has no stored guest password to unlock with", m.name),
            Some(
                "Only Testlab-provisioned machines with a local guest login can be unlocked automatically.",
            ),
        ));
    };
    let password = Zeroizing::new(guest.password);
    let password_chords = password_to_keycodes_safe(&password)?;

    // Pause active browser & headless `.guac` recordings while typing the guest password so
    // lock-screen keystroke timing/length is never captured.
    {
        let _recording_pause = st.active_consoles.pause_recordings(m.id);

        let cua = provider.require_cua()?;
        // Dismiss Windows Server Secure Attention Sequence (Ctrl+Alt+Del) or Win10/11 lock curtain.
        cua.send_key_sequence(
            &m.backend_ref,
            &[KeyChordStep::press(vec![
                keycode::LEFTCTRL,
                keycode::LEFTALT,
                keycode::DELETE,
            ])],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

        cua.send_key_sequence(
            &m.backend_ref,
            &[KeyChordStep::press(vec![keycode::SPACE])],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

        // Clear any stray characters in the password box before typing the password.
        cua.send_key_sequence(
            &m.backend_ref,
            &[
                KeyChordStep::press(vec![keycode::LEFTCTRL, keycode::A]),
                KeyChordStep::press(vec![keycode::BACKSPACE]),
            ],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

        let mut submit_chords = password_chords;
        submit_chords.push(vec![keycode::ENTER]);
        send_chord_sequence(provider, &m.backend_ref, &submit_chords, UNLOCK_KEY_PACE_MS).await?;
        pause_ms(UNLOCK_SHORT_SETTLE_MS).await;
    }

    for _ in 0..UNLOCK_POLL_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(UNLOCK_POLL_INTERVAL_MS)).await;
        if probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref())
            .await
            .as_ref()
            .is_some_and(WindowsSessionState::is_unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "send_key".into(),
                detail: "Signed into the Windows console desktop via virtual keyboard.".into(),
            });
        }
    }

    Ok(UnlockGuestResponse {
        unlocked: false,
        method: "send_key".into(),
        detail: if initial.is_none() {
            "Sent sign-in keystrokes via virtual keyboard, but the QEMU guest agent was unavailable to verify unlock.".into()
        } else {
            "Sent sign-in keystrokes via virtual keyboard, but Windows still appears to be on the lock or login screen.".into()
        },
    })
}

async fn unlock_linux(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<UnlockGuestResponse> {
    // 1. Check current graphical session state via loginctl.
    let initial = probe_linux_session(provider, &m.backend_ref).await;
    if initial.as_ref().is_some_and(|s| s.unlocked) {
        // Wake DPMS in case the unlocked virtual display blanked while idle.
        wake_linux_virtual_display(provider, &m.backend_ref).await;
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "Linux graphical console session is already active and unlocked.".into(),
        });
    }

    // 2. Try loginctl unlock-sessions (plus X11 DPMS wake) for an existing locked session.
    let unlock_args = vec!["-lc".into(), LINUX_LOGINCTL_UNLOCK_AND_WAKE.into()];
    if let Some(guest) = provider.as_guest()
        && let Ok(out) = guest
            .exec(
                &m.backend_ref,
                "/bin/sh",
                &unlock_args,
                Some(Duration::from_secs(15)),
            )
            .await
        && out.exit_code == 0
    {
        wake_linux_virtual_display(provider, &m.backend_ref).await;
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;
        if probe_linux_session(provider, &m.backend_ref)
            .await
            .is_some_and(|s| s.unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "loginctl".into(),
                detail: "Unlocked Linux graphical session via loginctl.".into(),
            });
        }
    }

    // 3. Fall back to typing the server-side decrypted guest password at the greeter/lock screen.
    let guest = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await?;
    let Some(guest) = guest.filter(|g| !g.password.is_empty()) else {
        return Err(LabError::conflict(
            format!("{} has no stored guest password to unlock with", m.name),
            Some(
                "Only Testlab-provisioned machines with a local guest login can be unlocked automatically.",
            ),
        ));
    };
    let password = Zeroizing::new(guest.password);
    let mut submit_chords = password_to_keycodes_safe(&password)?;
    submit_chords.push(vec![keycode::ENTER]);

    {
        let _recording_pause = st.active_consoles.pause_recordings(m.id);

        let cua = provider.require_cua()?;
        cua.send_key_sequence(
            &m.backend_ref,
            &[KeyChordStep::press(vec![keycode::ENTER])],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

        cua.send_key_sequence(
            &m.backend_ref,
            &[
                KeyChordStep::press(vec![keycode::LEFTCTRL, keycode::A]),
                KeyChordStep::press(vec![keycode::BACKSPACE]),
            ],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

        send_chord_sequence(provider, &m.backend_ref, &submit_chords, UNLOCK_KEY_PACE_MS).await?;
        pause_ms(UNLOCK_SHORT_SETTLE_MS).await;
    }

    for _ in 0..UNLOCK_POLL_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(UNLOCK_POLL_INTERVAL_MS)).await;
        if probe_linux_session(provider, &m.backend_ref)
            .await
            .is_some_and(|s| s.unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "send_key".into(),
                detail: "Signed into the Linux graphical desktop via virtual keyboard.".into(),
            });
        }
    }

    Ok(UnlockGuestResponse {
        unlocked: false,
        method: "send_key".into(),
        detail: if initial.is_none() {
            "Sent sign-in keystrokes via virtual keyboard, but the QEMU guest agent was unavailable to verify unlock.".into()
        } else {
            "Sent sign-in keystrokes via virtual keyboard, but no unlocked Linux graphical session was detected.".into()
        },
    })
}

async fn unlock_macos(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<UnlockGuestResponse> {
    let initial = probe_macos_session(provider, &m.backend_ref).await;
    if initial.as_ref().is_some_and(|s| s.unlocked && !s.locked) {
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "macOS graphical console desktop is already unlocked.".into(),
        });
    }

    let guest = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await?;
    let Some(guest) = guest.filter(|g| !g.password.is_empty()) else {
        return Err(LabError::conflict(
            format!("{} has no stored guest password to unlock with", m.name),
            Some(
                "Only Testlab-provisioned machines with a local guest login can be unlocked automatically.",
            ),
        ));
    };
    let password = Zeroizing::new(guest.password);
    let mut submit_chords = password_to_keycodes_safe(&password)?;
    submit_chords.push(vec![keycode::ENTER]);

    // Pause active browser & headless `.guac` recordings while typing the guest password.
    {
        let _recording_pause = st.active_consoles.pause_recordings(m.id);

        let cua = provider.require_cua()?;
        // Wake display / dismiss screen saver, clear any stray characters with Cmd+A + Backspace,
        // then type the server-decrypted password and press Enter in a single batched RPC.
        cua.send_key_sequence(
            &m.backend_ref,
            &[KeyChordStep::press(vec![keycode::SPACE])],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

        cua.send_key_sequence(
            &m.backend_ref,
            &[
                KeyChordStep::press(vec![keycode::LEFTMETA, keycode::A]),
                KeyChordStep::press(vec![keycode::BACKSPACE]),
            ],
            0,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

        send_chord_sequence(provider, &m.backend_ref, &submit_chords, UNLOCK_KEY_PACE_MS).await?;
        pause_ms(UNLOCK_SHORT_SETTLE_MS).await;
    }

    for _ in 0..UNLOCK_POLL_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(UNLOCK_POLL_INTERVAL_MS)).await;
        if probe_macos_session(provider, &m.backend_ref)
            .await
            .is_some_and(|s| s.unlocked && !s.locked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "send_key".into(),
                detail: "Unlocked macOS console desktop via virtual keyboard.".into(),
            });
        }
    }

    Ok(UnlockGuestResponse {
        unlocked: false,
        method: "send_key".into(),
        detail: if initial.is_none() {
            "Sent sign-in keystrokes via virtual keyboard, but the guest agent was unavailable to verify macOS unlock.".into()
        } else {
            "Sent sign-in keystrokes via virtual keyboard, but macOS still appears to be on the lock or login screen.".into()
        },
    })
}

/// Unlock or sign into a running machine's graphical console desktop server-side without exposing
/// guest credentials to the caller.
pub(crate) async fn unlock(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<UnlockGuestResponse> {
    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let resp = match m.os {
        OsFamily::Windows => unlock_windows(st, &m, provider.as_ref()).await?,
        OsFamily::Linux => unlock_linux(st, &m, provider.as_ref()).await?,
        OsFamily::MacOs => unlock_macos(st, &m, provider.as_ref()).await?,
    };

    audit(
        st,
        user,
        "machine.unlock",
        &m,
        serde_json::json!({
            "unlocked": resp.unlocked,
            "method": &resp.method,
        }),
    )
    .await?;

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_macos_probe_distinguishes_locked_and_unlocked() {
        assert_eq!(
            parse_macos_probe("MACOS_UNLOCKED=1;MACOS_LOCKED=0\n"),
            Some(MacOsSessionState {
                unlocked: true,
                locked: false
            })
        );
        assert_eq!(
            parse_macos_probe("noise\nMACOS_UNLOCKED=0;MACOS_LOCKED=1\n"),
            Some(MacOsSessionState {
                unlocked: false,
                locked: true
            })
        );
        assert_eq!(parse_macos_probe("unrelated"), None);
    }

    #[tokio::test]
    async fn linux_unlock_wakes_dpms_and_pauses_active_recordings_on_password_typing() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use lab_core::{ExecOutput, MachineState, ProviderKind, Resources};
        use lab_guac::RecordingControl;

        use crate::auth::{AuthMethod, CurrentUser};
        use crate::capacity::FixedProbe;
        use crate::config::Config;
        use crate::db::{self, TestDb};
        use crate::fake::FakeProvider;
        use crate::images::FakeImages;
        use crate::images::store::{GuestRecord, insert_guest};
        use crate::providers::{NodeHandle, NodeRegistry};
        use crate::secrets::SecretBox;
        use crate::state::{AppState, Deps};
        use crate::test_support::{HeaderIdentity, roomy_host};

        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        let db = test_db.pool.clone();
        db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
            .await
            .unwrap();
        let provider = Arc::new(FakeProvider::new());
        let nodes = Arc::new(NodeRegistry::new());
        nodes.register(Arc::new(NodeHandle::local(
            "local",
            "Local",
            provider.clone(),
            config.memory_reserve_mib,
        )));
        let st = AppState::try_new(Deps {
            config,
            db: db.clone(),
            nodes,
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();
        let (user, _) = db::upsert_user(&db, "alice@example.com", "Alice")
            .await
            .unwrap();
        let cur = CurrentUser::new(user.clone(), AuthMethod::Dev);
        let mid = Uuid::new_v4();
        let bref = "tl-alice-linux-unlock";
        provider.add_ours(
            bref,
            MachineState::Running,
            Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 25,
            },
        );
        let now = db::now();
        let m = Machine {
            id: mid,
            name: "linux-unlock".into(),
            owner_id: user.id,
            owner_login: user.login,
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-desktop".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "Local".into(),
            backend_ref: bref.into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 25,
            },
            packs: Vec::new(),
            ip_address: Some("192.168.122.10".into()),
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: now,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: now,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::normal(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        };
        db::insert_machine_on_node(&db, &m, "local").await.unwrap();
        insert_guest(
            &db,
            &st.secrets,
            &GuestRecord {
                machine_id: mid,
                image_id: None,
                hostname: "linux-unlock".into(),
                username: "labadmin".into(),
                password: "Secret123!".into(),
                seed_path: None,
            },
        )
        .await
        .unwrap();

        // 1. When `loginctl unlock-sessions` succeeds, verify X11 DPMS wake (`xset dpms force on`)
        //    is included in the unlock command AND a virtual display wake event is sent without
        //    sending spurious password keystrokes.
        let saw_xset = Arc::new(AtomicBool::new(false));
        let saw_xset_c = saw_xset.clone();
        let loginctl_unlocked = Arc::new(AtomicBool::new(false));
        let loginctl_unlocked_c = loginctl_unlocked.clone();
        *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
            let cmd = args.join(" ");
            if cmd.contains("loginctl unlock-sessions") {
                if cmd.contains("xset dpms force on") {
                    saw_xset_c.store(true, Ordering::SeqCst);
                }
                loginctl_unlocked_c.store(true, Ordering::SeqCst);
                return Some(ExecOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            let unlocked = i32::from(loginctl_unlocked_c.load(Ordering::SeqCst));
            Some(ExecOutput {
                exit_code: 0,
                stdout: format!("UNLOCKED={unlocked};LOCKED={};GREETER=0\n", 1 - unlocked),
                stderr: String::new(),
            })
        }));

        let resp = unlock(&st, &cur, mid).await.unwrap();
        assert!(resp.unlocked);
        assert_eq!(resp.method, "loginctl");
        assert!(
            saw_xset.load(Ordering::SeqCst),
            "must run xset dpms force on"
        );
        assert!(
            provider.sent_keys.lock().unwrap().is_empty(),
            "loginctl unlock must not inject password keystrokes"
        );
        assert!(
            !provider.sent_mouse.lock().unwrap().is_empty(),
            "loginctl unlock must send a virtual display wake event"
        );

        // 2. When falling back to password typing, active `.guac` recordings MUST be paused
        //    during `send_key` and resumed afterwards.
        let ctrl = RecordingControl::new();
        let _rec_guard =
            st.active_consoles
                .register_headless_recording(mid, Uuid::new_v4(), ctrl.clone());
        assert!(!ctrl.is_paused());

        *provider.exec_handler.lock().unwrap() = Some(Arc::new(|_prog, args| {
            let cmd = args.join(" ");
            if cmd.contains("loginctl unlock-sessions") {
                return Some(ExecOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "failed".into(),
                });
            }
            Some(ExecOutput {
                exit_code: 0,
                stdout: "UNLOCKED=0;LOCKED=1;GREETER=1\n".into(),
                stderr: String::new(),
            })
        }));
        let paused_during_send_key = Arc::new(AtomicBool::new(false));
        let paused_flag = paused_during_send_key.clone();
        let ctrl_check = ctrl.clone();
        *provider.on_mutate.lock().unwrap() = Some(Arc::new(move |method| {
            if method == "send_key" && ctrl_check.is_paused() {
                paused_flag.store(true, Ordering::SeqCst);
            }
        }));

        let _ = unlock(&st, &cur, mid).await.unwrap();
        assert!(
            paused_during_send_key.load(Ordering::SeqCst),
            "active recording must be paused while unlock() types password keystrokes"
        );
        assert!(
            !ctrl.is_paused(),
            "active recording must resume once unlock() finishes typing"
        );
    }
}
