//! Server-side graphical desktop unlock service for Windows and Linux guests.

use std::time::Duration;

use lab_core::keymap::{self, code as keycode};
use lab_core::{LabError, LabResult, Machine, OsFamily, Provider, UnlockGuestResponse};
use uuid::Uuid;

use super::input::send_chord_sequence;
use super::load_running_guest;
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

#[cfg(not(test))]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 800;
#[cfg(test)]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 1;

#[cfg(not(test))]
const UNLOCK_SHORT_SETTLE_MS: u64 = 300;
#[cfg(test)]
const UNLOCK_SHORT_SETTLE_MS: u64 = 1;

#[cfg(not(test))]
const UNLOCK_KEY_PACE_MS: u64 = 35;
#[cfg(test)]
const UNLOCK_KEY_PACE_MS: u64 = 0;

#[cfg(not(test))]
const UNLOCK_POLL_INTERVAL_MS: u64 = 1000;
#[cfg(test)]
const UNLOCK_POLL_INTERVAL_MS: u64 = 5;

#[cfg(not(test))]
const UNLOCK_POLL_ATTEMPTS: usize = 15;
#[cfg(test)]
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
        .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(15)))
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_linux_probe(&out.stdout))
        .flatten()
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
        if let Ok(out) = provider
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
    let password_chords = keymap::text_to_keycodes(&guest.password)?;

    // Dismiss Windows Server Secure Attention Sequence (Ctrl+Alt+Del) or Win10/11 lock curtain.
    provider
        .send_key(
            &m.backend_ref,
            &[keycode::LEFTCTRL, keycode::LEFTALT, keycode::DELETE],
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

    provider.send_key(&m.backend_ref, &[keycode::SPACE]).await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    // Clear any stray characters in the password box before typing the password.
    provider
        .send_key(&m.backend_ref, &[keycode::LEFTCTRL, keycode::A])
        .await?;
    provider
        .send_key(&m.backend_ref, &[keycode::BACKSPACE])
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    send_chord_sequence(
        provider,
        &m.backend_ref,
        &password_chords,
        UNLOCK_KEY_PACE_MS,
    )
    .await?;
    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;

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
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "Linux graphical console session is already active and unlocked.".into(),
        });
    }

    // 2. Try loginctl unlock-sessions for an existing locked session.
    let unlock_args = vec!["-lc".into(), "loginctl unlock-sessions".into()];
    if let Ok(out) = provider
        .exec(
            &m.backend_ref,
            "/bin/sh",
            &unlock_args,
            Some(Duration::from_secs(15)),
        )
        .await
        && out.exit_code == 0
    {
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
    let password_chords = keymap::text_to_keycodes(&guest.password)?;

    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

    provider
        .send_key(&m.backend_ref, &[keycode::LEFTCTRL, keycode::A])
        .await?;
    provider
        .send_key(&m.backend_ref, &[keycode::BACKSPACE])
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    send_chord_sequence(
        provider,
        &m.backend_ref,
        &password_chords,
        UNLOCK_KEY_PACE_MS,
    )
    .await?;
    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;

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

/// Unlock or sign into a running machine's graphical console desktop server-side without exposing
/// guest credentials to the caller.
pub(crate) async fn unlock(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<UnlockGuestResponse> {
    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let resp = match m.os {
        OsFamily::Windows => unlock_windows(st, &m, provider.as_ref()).await?,
        OsFamily::Linux => unlock_linux(st, &m, provider.as_ref()).await?,
        OsFamily::MacOs => {
            return Err(LabError::unsupported("Unlocking macOS guests"));
        }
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
