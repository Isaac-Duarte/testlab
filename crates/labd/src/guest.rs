//! WP-26: is the guest up? Start and Restart wait for the QEMU guest agent to answer before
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
/// A boot this recent (a Start, Restart or create job, or the machine's state changing) means
/// a guest agent that doesn't answer is most likely still starting.
pub const RECENT_BOOT: Duration = Duration::from_secs(5 * 60);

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
        OsFamily::ChromeOs => "ChromeOS",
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
}
