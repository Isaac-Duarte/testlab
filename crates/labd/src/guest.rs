//! Guest readiness probes: Start and Restart wait for the QEMU guest agent to answer before
//! they succeed (so Check status right after works), and a guest agent that doesn't answer
//! right after a boot is explained as "still starting", not "install the guest agent".

use std::sync::Arc;
use std::time::{Duration, Instant};

use lab_core::{JobKind, LabError, LabResult, Machine, OsFamily, Provider};

use crate::db;
use crate::jobs::JobCtx;
use crate::state::AppState;

/// How often a waiting job asks the guest agent.
pub const POLL: Duration = Duration::from_secs(3);
/// How often a waiting job checks whether a Linux desktop's graphical session is up.
pub const DESKTOP_POLL: Duration = Duration::from_secs(2);
/// A boot this recent (a Start, Restart or create job, or the machine's state changing) means
/// a guest agent that doesn't answer is most likely still starting.
pub const RECENT_BOOT: Duration = Duration::from_mins(5);

/// Shell command that succeeds once a Linux desktop's graphical session (GDM + GNOME Shell)
/// is active, so the browser console and screenshots show the desktop instead of a black screen.
pub const DESKTOP_READY_CMD: &str =
    "systemctl is-active --quiet graphical.target && pgrep -x gnome-shell >/dev/null 2>&1";

/// Does this machine boot a Linux graphical desktop (e.g. `ubuntu-24.04-desktop`)?
pub fn is_linux_desktop(os: OsFamily, os_variant: &str) -> bool {
    os == OsFamily::Linux
        && crate::catalog::Catalog::embedded()
            .os_entry(os_variant)
            .is_some_and(crate::catalog::OsEntry::is_linux_desktop)
}

/// Probe whether the Linux graphical desktop session is up inside the guest.
pub async fn desktop_ready(provider: &Arc<dyn Provider>, backend_ref: &str) -> bool {
    let args = vec!["-c".to_owned(), DESKTOP_READY_CMD.to_owned()];
    matches!(
        provider
            .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(10)))
            .await,
        Ok(out) if out.exit_code == 0
    )
}

/// Wait until a Linux desktop's graphical session (`gnome-shell` on `graphical.target`) is up,
/// bounded by `limit`.
///
/// Returns `Ok(true)` once the desktop is running, or `Ok(false)` on timeout or cancellation
/// (degrading gracefully so a slow desktop boot never fails machine creation, start, or reboot).
pub async fn wait_desktop_ready(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    limit: Duration,
    progress: Option<f32>,
) -> LabResult<bool> {
    wait_desktop_ready_with_poll(ctx, provider, backend_ref, limit, DESKTOP_POLL, progress).await
}

pub(crate) async fn wait_desktop_ready_with_poll(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    limit: Duration,
    poll: Duration,
    progress: Option<f32>,
) -> LabResult<bool> {
    let started = tokio::time::Instant::now();
    let mut logged_waiting = false;
    let mut logged_min = 0;
    loop {
        if desktop_ready(provider, backend_ref).await {
            if logged_waiting {
                ctx.log(format!(
                    "Desktop session is ready ({} s)",
                    started.elapsed().as_secs()
                ))
                .await?;
            }
            return Ok(true);
        }
        let waited = started.elapsed();
        if waited >= limit {
            ctx.log(
                "The desktop session didn't finish loading within the wait limit; continuing anyway.",
            )
            .await?;
            return Ok(false);
        }
        if !logged_waiting {
            logged_waiting = true;
            ctx.log("Waiting for the desktop to load").await?;
        }
        ctx.update_quiet(
            format!("Waiting for the desktop to load ({} s)", waited.as_secs()),
            progress,
        )
        .await?;
        let minutes = waited.as_secs() / 60;
        if minutes > logged_min {
            logged_min = minutes;
            ctx.log(format!(
                "Still waiting for the desktop to load: {minutes} min"
            ))
            .await?;
        }
        let sleep_for = poll.min(limit.saturating_sub(waited));
        tokio::select! {
            () = tokio::time::sleep(sleep_for) => {}
            () = ctx.cancellation().cancelled() => return Ok(false),
        }
    }
}

/// The command that prints seconds since the guest booted (also how tests recognise it).
pub fn uptime_command(os: OsFamily) -> (&'static str, Vec<String>) {
    match os {
        OsFamily::Windows => (
            crate::images::golden::POWERSHELL,
            vec![
                "-NoProfile".into(),
                "-Command".into(),
                "[int]((Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime).TotalSeconds".into(),
            ],
        ),
        _ => ("/bin/cat", vec!["/proc/uptime".into()]),
    }
}

/// Seconds since the guest booted, through the guest agent; None if it doesn't answer.
pub async fn uptime(provider: &Arc<dyn Provider>, backend_ref: &str, os: OsFamily) -> Option<u64> {
    let (prog, args) = uptime_command(os);
    let out = provider
        .exec(backend_ref, prog, &args, Some(Duration::from_secs(20)))
        .await
        .ok()?;
    if out.exit_code != 0 {
        return None;
    }
    let first = out.stdout.split_whitespace().next()?;
    first.parse::<f64>().ok().map(|s| s.max(0.0) as u64)
}

/// Does Testlab know this machine has the guest agent? Machines cloned from a Testlab image
/// (they have a `machine_guest` row: Windows goldens, Ubuntu cloud images) do. Imported
/// machines and ones installed from an ISO by hand may not, and Start stays quick for them.
pub async fn expects_agent(st: &AppState, m: &Machine) -> bool {
    !m.imported
        && matches!(m.os, OsFamily::Windows | OsFamily::Linux)
        && crate::images::store::get_guest_raw(&st.db, m.id)
            .await
            .ok()
            .flatten()
            .is_some()
}

pub fn os_word(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "Windows",
        OsFamily::Linux => "Linux",
        OsFamily::MacOs => "macOS",
    }
}

/// Wait until the guest agent answers, up to `limit`. With `booted_after`, only an answer
/// from a boot after that moment counts (a restart: the old boot's agent may still answer
/// for a few seconds). The job's message counts the seconds; its log gets a line a minute.
pub async fn wait_up(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    limit: Duration,
    booted_after: Option<Instant>,
    progress: f32,
) -> LabResult<Duration> {
    let os = os_word(m.os);
    let started = Instant::now();
    let mut saw_down = false;
    let mut logged_min = 0;
    loop {
        match uptime(provider, &m.backend_ref, m.os).await {
            Some(up) => {
                let fresh = match booted_after {
                    None => true,
                    // Its clock may have jumped after the boot: having seen the agent gone
                    // counts as a boot too.
                    Some(t) => saw_down || up <= t.elapsed().as_secs() + 10,
                };
                if fresh {
                    if is_linux_desktop(m.os, &m.os_variant) {
                        let remaining = limit.saturating_sub(started.elapsed());
                        let _ = wait_desktop_ready(
                            ctx,
                            provider,
                            &m.backend_ref,
                            remaining,
                            Some(progress),
                        )
                        .await?;
                    }
                    return Ok(started.elapsed());
                }
            }
            None => saw_down = true,
        }
        let waited = started.elapsed();
        if waited >= limit {
            return Err(LabError::backend(
                format!(
                    "{} is on, but {os} didn't answer within {} min (the guest agent didn't respond)",
                    m.name,
                    limit.as_secs().div_ceil(60)
                ),
                Some("Open its console to see where it is."),
            ));
        }
        ctx.update_quiet(
            format!("Waiting for {os} to start ({} s)", waited.as_secs()),
            Some(progress),
        )
        .await?;
        let minutes = waited.as_secs() / 60;
        if minutes > logged_min {
            logged_min = minutes;
            ctx.log(format!("Still waiting for {os} to start: {minutes} min"))
                .await?;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The provider's "the QEMU guest agent is not running" error (lab-libvirt).
pub fn is_no_agent(e: &LabError) -> bool {
    e.to_string().contains("guest agent is not running")
}

/// Did the machine boot in the last [`RECENT_BOOT`]? A Start, Restart or create job on it
/// (running or finished), or its state changing (started outside Testlab).
pub async fn booted_recently(st: &AppState, m: &Machine) -> bool {
    let since = db::now() - RECENT_BOOT;
    if m.state_changed_at > since {
        return true;
    }
    db::list_jobs(&st.db, Some(m.id), 20)
        .await
        .unwrap_or_default()
        .iter()
        .any(|j| {
            matches!(
                j.kind,
                JobKind::StartMachine | JobKind::RebootMachine | JobKind::CreateMachine
            ) && j.updated_at > since
        })
}

/// Explain a guest agent that doesn't answer: right after a boot the guest is still
/// starting; on a machine cloned from a Testlab image the agent is installed, so it is
/// busy or restarting. Only other machines keep the "install the guest agent" advice.
pub async fn explain_no_agent(st: &AppState, m: &Machine, e: LabError) -> LabError {
    if !is_no_agent(&e) {
        return e;
    }
    let os = os_word(m.os);
    if booted_recently(st, m).await {
        return LabError::conflict(
            format!("{os} is still starting, so the guest agent isn't answering yet"),
            Some("Try again in a minute."),
        );
    }
    if expects_agent(st, m).await {
        return LabError::conflict(
            "The guest agent isn't answering",
            Some(&format!(
                "If {os} is restarting or updating, try again in a minute. If it keeps failing, restart the machine."
            )),
        );
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_agent_is_recognised() {
        let e = LabError::backend(
            "the QEMU guest agent is not running in this VM (Guest agent is not responding)",
            Some(lab_libvirt::agent::AGENT_HINT),
        );
        assert!(is_no_agent(&e));
        assert!(!is_no_agent(&LabError::backend("disk full", None)));
    }

    #[test]
    fn uptime_commands() {
        assert_eq!(uptime_command(OsFamily::Linux).0, "/bin/cat");
        assert!(uptime_command(OsFamily::Windows).1[2].contains("LastBootUpTime"));
    }

    #[test]
    fn is_linux_desktop_identifies_desktop_only() {
        assert!(is_linux_desktop(OsFamily::Linux, "ubuntu-24.04-desktop"));
        assert!(!is_linux_desktop(OsFamily::Linux, "ubuntu-24.04-server"));
        assert!(!is_linux_desktop(OsFamily::Windows, "win11-24h2"));
        assert!(!is_linux_desktop(OsFamily::Windows, "ubuntu-24.04-desktop"));
        assert!(!is_linux_desktop(OsFamily::Linux, "unknown-variant"));
    }
}
