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
    let Some(guest) = provider.as_guest() else {
        return false;
    };
    let args = vec!["-c".to_owned(), DESKTOP_READY_CMD.to_owned()];
    matches!(
        guest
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
        if ctx.cancellation().is_cancelled() {
            return Ok(false);
        }
        if desktop_ready(provider, backend_ref).await {
            if ctx.cancellation().is_cancelled() {
                return Ok(false);
            }
            if logged_waiting {
                ctx.log(format!(
                    "Desktop session is ready ({} s)",
                    started.elapsed().as_secs()
                ))
                .await?;
            }
            return Ok(true);
        }
        if ctx.cancellation().is_cancelled() {
            return Ok(false);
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
        OsFamily::MacOs => (
            "/bin/sh",
            vec![
                "-c".into(),
                "boot=$(sysctl -n kern.boottime | sed -n 's/.*sec = \\([0-9]*\\).*/\\1/p'); [ -n \"$boot\" ] && echo $(($(date +%s) - boot))".into(),
            ],
        ),
        OsFamily::Linux => ("/bin/cat", vec!["/proc/uptime".into()]),
    }
}

/// Seconds since the guest booted, through the guest agent; None if it doesn't answer.
pub async fn uptime(provider: &Arc<dyn Provider>, backend_ref: &str, os: OsFamily) -> Option<u64> {
    let guest = provider.as_guest()?;
    let (prog, args) = uptime_command(os);
    let out = guest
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
    if m.imported {
        return false;
    }
    if m.os == OsFamily::MacOs {
        return true;
    }
    matches!(m.os, OsFamily::Windows | OsFamily::Linux)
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
        if ctx.cancellation().is_cancelled() {
            return Err(LabError::conflict("Waiting for guest was cancelled", None));
        }
        match uptime(provider, &m.backend_ref, m.os).await {
            Some(up) => {
                if ctx.cancellation().is_cancelled() {
                    return Err(LabError::conflict("Waiting for guest was cancelled", None));
                }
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
                        if ctx.cancellation().is_cancelled() {
                            return Err(LabError::conflict(
                                "Waiting for guest was cancelled",
                                None,
                            ));
                        }
                    }
                    return Ok(started.elapsed());
                }
            }
            None => saw_down = true,
        }
        if ctx.cancellation().is_cancelled() {
            return Err(LabError::conflict("Waiting for guest was cancelled", None));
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
        tokio::select! {
            () = tokio::time::sleep(POLL) => {}
            () = ctx.cancellation().cancelled() => {
                return Err(LabError::conflict("Waiting for guest was cancelled", None));
            }
        }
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

/// Windows PowerShell command that refreshes storage cache and expands the OS partition
/// to its maximum supported size (no-op if already at maximum).
///
/// When `C:` cannot expand contiguously (`SizeMax <= Size + 1MB`) because Windows Setup
/// placed a `WinRE` Recovery partition immediately after it, checks that there is genuine
/// trailing unallocated space (`> 16MB`) on the same disk AND that the partition following
/// `C:` is the sole/last partition on the disk AND is strictly a Recovery partition
/// (GPT type `{de94bba4-06d1-4d40-a16a-bfd50179d6ac}` or MBR `Type -eq 'Recovery'`). Only
/// then does it disable `WinRE` (`reagentc.exe /disable`), remove that blocking Recovery
/// partition (`Remove-Partition -Confirm:$false`, falling back to `diskpart` override when
/// protected GPT attributes block `Remove-Partition`), refresh the storage cache, re-query
/// `Get-PartitionSupportedSize`, and expand `C:`. Non-Recovery partitions and disks without
/// trailing unallocated space are never modified.
pub(crate) const WINDOWS_EXPAND_DISK_SCRIPT: &str = "\
$ErrorActionPreference = 'Stop'; \
try { Update-HostStorageCache } catch {}; \
$drive = $env:SystemDrive.Substring(0,1); \
$p = Get-Partition -DriveLetter $drive; \
$max = (Get-PartitionSupportedSize -DriveLetter $drive).SizeMax; \
$removedRec = $false; \
if ($max -le $p.Size + 1MB) { \
    $disk = Get-Disk -Number $p.DiskNumber; \
    $after = @(Get-Partition -DiskNumber $p.DiskNumber | Where-Object { $_.Offset -gt $p.Offset } | Sort-Object Offset); \
    if ($after.Count -eq 1) { \
        $rec = $after[0]; \
        $isRec = ($rec.GptType -eq '{de94bba4-06d1-4d40-a16a-bfd50179d6ac}') -or ((-not $rec.GptType) -and ($rec.Type -eq 'Recovery')); \
        $trailing = [int64]$disk.Size - ([int64]$rec.Offset + [int64]$rec.Size); \
        if ($isRec -and $trailing -gt 16MB) { \
            try { & reagentc.exe /disable *> $null } catch {}; \
            $global:LASTEXITCODE = 0; \
            try { \
                Remove-Partition -DiskNumber $rec.DiskNumber -PartitionNumber $rec.PartitionNumber -Confirm:$false \
            } catch { \
                $err = $_; \
                $ErrorActionPreference = 'Continue'; \
                @(\"select disk $($rec.DiskNumber)\", \"select partition $($rec.PartitionNumber)\", 'delete partition override', 'exit') | & diskpart.exe *> $null; \
                $rc = $LASTEXITCODE; \
                $ErrorActionPreference = 'Stop'; \
                if ($rc -ne 0) { throw $err }; \
                $global:LASTEXITCODE = 0 \
            }; \
            $removedRec = $true; \
            try { Update-HostStorageCache } catch {}; \
            $max = (Get-PartitionSupportedSize -DriveLetter $drive).SizeMax \
        } \
    } \
}; \
if ($max -gt $p.Size) { \
    Resize-Partition -DriveLetter $drive -Size $max; \
    if ($removedRec) { \
        Write-Output \"expanded-after-removing-recovery:$($p.Size)->$max\" \
    } else { \
        Write-Output \"expanded:$($p.Size)->$max\" \
    } \
} else { \
    Write-Output \"already-max:$($p.Size)\" \
}";

/// POSIX shell script that expands the Linux root partition (raw partition or LVM PV/LV)
/// and grows its filesystem (`ext2/3/4`, `xfs`, or `btrfs`). Idempotent when already full size.
const LINUX_EXPAND_DISK_SCRIPT: &str = r#"set -eu
ROOT_DEV="$(findmnt -n -o SOURCE /)"
ROOT_DEV="${ROOT_DEV%%\[*}"
FSTYPE="$(findmnt -n -o FSTYPE /)"

grow_part() {
  PART="$1"
  PK="$(lsblk -no PKNAME "$PART" 2>/dev/null | head -n1 | tr -d '[:space:]')"
  [ -n "$PK" ] || return 0
  DISK="/dev/$PK"
  PNUM="$(lsblk -no PARTN "$PART" 2>/dev/null | head -n1 | tr -d '[:space:]')"
  if [ -z "$PNUM" ]; then
    PNUM="$(printf '%s' "$PART" | sed -n 's/^.*[^0-9]\([0-9][0-9]*\)$/\1/p')"
  fi
  [ -n "$PNUM" ] || return 0
  if command -v growpart >/dev/null 2>&1; then
    rc=0
    growpart "$DISK" "$PNUM" || rc=$?
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 1 ]; then
      return "$rc"
    fi
  fi
}

DEV_TYPE="$(lsblk -no TYPE "$ROOT_DEV" 2>/dev/null | head -n1 | tr -d '[:space:]')"
if [ "$DEV_TYPE" = "lvm" ]; then
  VG="$(lvs --noheadings -o vg_name "$ROOT_DEV" | tr -d '[:space:]')"
  for PV in $(pvs --noheadings -o pv_name -S "vg_name=$VG"); do
    grow_part "$PV"
    pvresize "$PV"
  done
  FREE="$(vgs --noheadings --nosuffix --units b -o vg_free "$VG" | tr -d '[:space:]')"
  if [ "${FREE:-0}" -gt 0 ]; then
    lvextend -l +100%FREE "$ROOT_DEV"
  fi
elif [ "$DEV_TYPE" = "part" ]; then
  grow_part "$ROOT_DEV"
fi

case "$FSTYPE" in
  ext2|ext3|ext4)
    resize2fs "$ROOT_DEV"
    ;;
  xfs)
    xfs_growfs /
    ;;
  btrfs)
    btrfs filesystem resize max /
    ;;
  *)
    echo "unsupported root filesystem: $FSTYPE" >&2
    exit 1
    ;;
esac
"#;

/// Build the guest-agent `(program, args)` command to expand the OS partition and filesystem
/// for `os`, or `None` when automatic expansion is not supported on that OS family.
pub fn expand_disk_command(os: OsFamily) -> Option<(&'static str, Vec<String>)> {
    match os {
        OsFamily::Windows => Some((
            crate::images::golden::POWERSHELL,
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                WINDOWS_EXPAND_DISK_SCRIPT.into(),
            ],
        )),
        OsFamily::Linux => Some((
            "/bin/sh",
            vec!["-c".into(), LINUX_EXPAND_DISK_SCRIPT.into()],
        )),
        OsFamily::MacOs => None,
    }
}

/// Best-effort expansion of the guest's root partition and filesystem via the guest agent.
///
/// Returns `Ok(true)` if the expansion ran cleanly (or the disk is already full size),
/// or `Ok(false)` if the guest agent was unavailable or expansion failed. Logs clearly to
/// `ctx.log` and never fails the surrounding job.
pub async fn expand_disk(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<bool> {
    let Some((prog, args)) = expand_disk_command(m.os) else {
        ctx.log(format!(
            "Skipping automatic disk expansion on {} (expand the volume inside the guest if needed).",
            os_word(m.os)
        ))
        .await?;
        return Ok(true);
    };
    ctx.log("Expanding the guest partition and filesystem")
        .await?;
    let exec_res = match provider.require_guest() {
        Ok(guest) => {
            guest
                .exec(&m.backend_ref, prog, &args, Some(Duration::from_secs(120)))
                .await
        }
        Err(e) => Err(e),
    };
    match exec_res {
        Ok(out) if out.exit_code == 0 => {
            let detail = out.stdout.trim();
            if detail.is_empty() {
                ctx.log("Expanded the guest filesystem").await?;
            } else {
                ctx.log(format!("Expanded the guest filesystem ({detail})"))
                    .await?;
            }
            Ok(true)
        }
        Ok(out) => {
            let err = out.stderr.trim();
            let msg = if err.is_empty() {
                out.stdout.trim()
            } else {
                err
            };
            ctx.log(format!(
                "Couldn't expand the guest filesystem automatically (exit {}): {msg}. \
                 The virtual disk was resized; expand the partition inside the guest or restart later to retry.",
                out.exit_code
            ))
            .await?;
            Ok(false)
        }
        Err(e) => {
            ctx.log(format!(
                "Couldn't reach the guest agent to expand the filesystem: {e}. \
                 The virtual disk was resized; it will retry on the next start."
            ))
            .await?;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_agent_is_recognised() {
        let e = LabError::backend(
            "the QEMU guest agent is not running in this VM (Guest agent is not responding)",
            Some(lab_core::agent::AGENT_HINT),
        );
        assert!(is_no_agent(&e));
        assert!(!is_no_agent(&LabError::backend("disk full", None)));
    }

    #[test]
    fn uptime_commands() {
        assert_eq!(uptime_command(OsFamily::Linux).0, "/bin/cat");
        assert!(uptime_command(OsFamily::Windows).1[2].contains("LastBootUpTime"));
        let mac = uptime_command(OsFamily::MacOs);
        assert_eq!(mac.0, "/bin/sh");
        assert!(mac.1[1].contains("sysctl -n kern.boottime"));
    }

    #[test]
    fn is_linux_desktop_identifies_desktop_only() {
        assert!(is_linux_desktop(OsFamily::Linux, "ubuntu-24.04-desktop"));
        assert!(!is_linux_desktop(OsFamily::Linux, "ubuntu-24.04-server"));
        assert!(!is_linux_desktop(OsFamily::Windows, "win11-24h2"));
        assert!(!is_linux_desktop(OsFamily::Windows, "ubuntu-24.04-desktop"));
        assert!(!is_linux_desktop(OsFamily::Linux, "unknown-variant"));
    }

    #[test]
    fn expand_disk_command_windows() {
        let (prog, args) = expand_disk_command(OsFamily::Windows).expect("windows command");
        assert_eq!(prog, crate::images::golden::POWERSHELL);
        assert_eq!(args[0], "-NoProfile");
        assert_eq!(args[1], "-NonInteractive");
        assert_eq!(args[2], "-Command");
        let script = &args[3];
        assert!(script.contains("Update-HostStorageCache"));
        assert!(script.contains("$env:SystemDrive.Substring(0,1)"));
        assert!(script.contains("Get-PartitionSupportedSize"));
        assert!(script.contains("SizeMax"));
        assert!(script.contains("Resize-Partition"));
        // Blocking trailing WinRE Recovery partition safety guards + cleanup.
        assert!(script.contains("Where-Object { $_.Offset -gt $p.Offset } | Sort-Object Offset"));
        assert!(script.contains("if ($after.Count -eq 1)"));
        assert!(script.contains("{de94bba4-06d1-4d40-a16a-bfd50179d6ac}"));
        assert!(script.contains("$rec.Type -eq 'Recovery'"));
        assert!(script.contains("$trailing -gt 16MB"));
        assert!(script.contains("reagentc.exe /disable"));
        assert!(script.contains(
            "Remove-Partition -DiskNumber $rec.DiskNumber -PartitionNumber $rec.PartitionNumber -Confirm:$false"
        ));
        assert!(script.contains("delete partition override"));
        assert!(script.contains("expanded-after-removing-recovery:"));
        assert!(script.contains("already-max:"));
        // Storage cache is refreshed both before initial query and after removing Recovery.
        assert!(
            script.matches("Update-HostStorageCache").count() >= 2,
            "must refresh storage cache before querying and after removing Recovery"
        );
        // Get-PartitionSupportedSize is re-queried after removing Recovery before Resize-Partition.
        let remove_pos = script.find("Remove-Partition").unwrap();
        let requery_pos = script.rfind("Get-PartitionSupportedSize").unwrap();
        let resize_pos = script.find("Resize-Partition").unwrap();
        assert!(remove_pos < requery_pos && requery_pos < resize_pos);
        // Basic syntax sanity: balanced braces, parens, and quotes.
        assert_eq!(script.matches('{').count(), script.matches('}').count());
        assert_eq!(script.matches('(').count(), script.matches(')').count());
        assert_eq!(script.matches('\'').count() % 2, 0);
        assert_eq!(script.matches('"').count() % 2, 0);
    }

    #[test]
    fn expand_disk_command_linux() {
        let (prog, args) = expand_disk_command(OsFamily::Linux).expect("linux command");
        assert_eq!(prog, "/bin/sh");
        assert_eq!(args[0], "-c");
        let script = &args[1];
        assert!(script.contains("findmnt -n -o SOURCE /"));
        assert!(script.contains("findmnt -n -o FSTYPE /"));
        assert!(
            script
                .contains("lsblk -no PKNAME \"$PART\" 2>/dev/null | head -n1 | tr -d '[:space:]'")
        );
        assert!(
            script.contains("lsblk -no PARTN \"$PART\" 2>/dev/null | head -n1 | tr -d '[:space:]'")
        );
        assert!(
            script.contains(
                "lsblk -no TYPE \"$ROOT_DEV\" 2>/dev/null | head -n1 | tr -d '[:space:]'"
            )
        );
        assert!(script.contains("growpart"));
        assert!(script.contains("pvresize"));
        assert!(script.contains("lvextend -l +100%FREE"));
        assert!(script.contains("resize2fs"));
        assert!(script.contains("xfs_growfs /"));
        assert!(script.contains("btrfs filesystem resize max /"));
    }

    #[cfg(unix)]
    #[test]
    fn linux_expand_disk_script_trims_lsblk_whitespace() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("calls.log");

        let write_stub = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).expect("write stub");
            let mut perms = std::fs::metadata(&p).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).expect("chmod");
        };

        write_stub(
            "findmnt",
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *SOURCE*) printf '/dev/vda1\\n' ;;\n\
               *FSTYPE*) printf 'ext4\\n' ;;\n\
             esac\n",
        );
        // Simulate Ubuntu 24.04 util-linux `lsblk` right-aligning PARTN (`" 1"`) and padding columns.
        write_stub(
            "lsblk",
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *PKNAME*) printf ' vda \\n' ;;\n\
               *PARTN*)  printf ' 1\\n' ;;\n\
               *TYPE*)   printf ' part \\n' ;;\n\
             esac\n",
        );
        write_stub(
            "growpart",
            &format!(
                "#!/bin/sh\n\
                 printf 'growpart:[%s]:[%s]\\n' \"$1\" \"$2\" >> '{}'\n",
                log_path.display()
            ),
        );
        write_stub(
            "resize2fs",
            &format!(
                "#!/bin/sh\n\
                 printf 'resize2fs:[%s]\\n' \"$1\" >> '{}'\n",
                log_path.display()
            ),
        );

        let (prog, args) = expand_disk_command(OsFamily::Linux).expect("linux command");
        let path_env = format!("{}:/usr/bin:/bin", dir.path().display());
        let out = std::process::Command::new(prog)
            .args(&args)
            .env("PATH", path_env)
            .output()
            .expect("run expand script");
        assert!(
            out.status.success(),
            "script failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let calls = std::fs::read_to_string(&log_path).expect("read log");
        assert_eq!(calls, "growpart:[/dev/vda]:[1]\nresize2fs:[/dev/vda1]\n");
    }

    #[test]
    fn expand_disk_command_macos_is_none() {
        assert!(expand_disk_command(OsFamily::MacOs).is_none());
    }
}
