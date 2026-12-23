//! Guest command execution helpers: clean shell invocation (PowerShell / `cmd` / `sh`),
//! PowerShell CLIXML + `NativeCommandError` stderr scrubbing, and reusable interactive desktop
//! session execution for Windows and Linux guests.
//!
//! Used by `POST /api/machines/{id}/exec` (`interactive: true` and `shell: "powershell" | "cmd" |
//! "sh"`) and designed to be reused directly by interactive desktop tools (UI tree inspection,
//! clipboard access, etc.).

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{ExecOutput, ExecShell, LabError, LabResult, Machine, OsFamily, Provider};
use serde::Deserialize;
use uuid::Uuid;

use crate::images::golden::POWERSHELL;
use crate::state::AppState;

/// Windows Command Prompt executable path inside Windows guests.
pub const CMD_EXE: &str = r"C:\Windows\System32\cmd.exe";

/// Exit code and stdout marker emitted by interactive wrappers when no active desktop session exists.
pub const NO_SESSION_EXIT_CODE: i32 = 78;
pub const NO_SESSION_MARKER: &str = "TESTLAB_NO_SESSION";

/// Sentinel prefix framing the structured JSON result printed by the Windows interactive wrapper.
pub const WIN_IX_RESULT_PREFIX: &str = "TESTLAB_IX_JSON:";

/// Opt-in Windows user-session named-pipe name (`\\.\pipe\testlab-interactive`) used when a
/// generic reusable interactive helper is running in the guest, falling back to a transient
/// Scheduled Task when absent (ADR-0008).
pub(crate) const WIN_INTERACTIVE_PIPE_NAME: &str = "testlab-interactive";

/// PowerShell prelude injected before user commands to ensure UTF-8 stdout/stderr encoding under
/// Windows PowerShell 5.1 and 7+, suppress verbose `CategoryInfo` formatting, and prevent native
/// command stderr from terminating scripts under PowerShell 7+.
pub const POWERSHELL_CLEAN_PRELUDE: &str = "try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}; $OutputEncoding = [Text.UTF8Encoding]::new($false); $ErrorView = 'ConciseView'; $PSNativeCommandUseErrorActionPreference = $false; ";

/// Payload executed either directly via QGA or inside an interactive desktop session.
#[derive(Debug, Clone, Copy)]
pub(crate) enum GuestPayload<'a> {
    Shell {
        shell: ExecShell,
        command: &'a str,
    },
    Direct {
        program: &'a str,
        args: &'a [String],
    },
}

/// Resolve the guest's local interactive username from stored credentials, defaulting to
/// `"labadmin"` if absent or containing unexpected characters.
pub(crate) async fn resolve_guest_username(st: &AppState, machine_id: Uuid) -> String {
    let raw = crate::images::store::get_guest(&st.db, &st.secrets, machine_id)
        .await
        .ok()
        .flatten()
        .map(|g| g.username);
    sanitize_guest_username(raw.as_deref())
}

fn sanitize_guest_username(raw: Option<&str>) -> String {
    match raw {
        Some(u)
            if !u.is_empty()
                && u.len() <= 64
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) =>
        {
            u.to_owned()
        }
        _ => "labadmin".to_owned(),
    }
}

/// UTF-8 byte order mark (`0xEF 0xBB 0xBF`) prepended to `.ps1` scripts so Windows PowerShell
/// 5.1 decodes them as UTF-8 instead of the legacy system ANSI codepage.
pub const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// Guest directory holding per-invocation Windows interactive runner, payload, and output files.
pub(crate) fn windows_interactive_run_dir(run_id: &str) -> String {
    format!(r"C:\Windows\Temp\testlab-ix-{run_id}")
}

/// Guest path for the staged SYSTEM-level Windows interactive wrapper `.ps1` script.
pub(crate) fn windows_interactive_wrapper_path(run_id: &str) -> String {
    format!(r"C:\Windows\Temp\testlab-ix-{run_id}-wrap.ps1")
}

/// Prefix `script` with a UTF-8 BOM (idempotently) for Windows PowerShell 5.1 `.ps1` files.
fn ps1_utf8_bom_bytes(script: &str) -> Vec<u8> {
    let stripped = script.strip_prefix('\u{FEFF}').unwrap_or(script);
    let mut bytes = Vec::with_capacity(UTF8_BOM.len() + stripped.len());
    bytes.extend_from_slice(UTF8_BOM);
    bytes.extend_from_slice(stripped.as_bytes());
    bytes
}

/// Write a UTF-8 BOM-prefixed `.ps1` script to a `0600` local tempfile and upload it into the
/// guest via [`lab_core::GuestProvider::push_file`].
async fn stage_windows_ps1(
    provider: &dyn Provider,
    backend_ref: &str,
    guest_path: &str,
    script: &str,
) -> LabResult<()> {
    use tokio::io::AsyncWriteExt as _;

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("wrapper.ps1");
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&local).await.map_err(crate::error::internal)?;
    let bytes = ps1_utf8_bom_bytes(script);
    f.write_all(&bytes).await.map_err(crate::error::internal)?;
    f.flush().await.map_err(crate::error::internal)?;
    drop(f);

    provider
        .require_guest()?
        .push_file(backend_ref, &local, guest_path)
        .await?;
    Ok(())
}

/// Best-effort cleanup of the staged wrapper, per-run directory, and transient scheduled task if
/// `powershell.exe -File` failed to launch or timed out before its `finally` block ran.
async fn cleanup_windows_interactive_files(
    provider: &dyn Provider,
    backend_ref: &str,
    run_id: &str,
    wrapper_path: &str,
) {
    let run_dir = windows_interactive_run_dir(run_id);
    let cleanup_cmd = format!(
        "Unregister-ScheduledTask -TaskName 'TestlabIx-{run_id}' -Confirm:$false -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath '{run_dir}' -Recurse -Force -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath '{wrapper_path}' -Force -ErrorAction SilentlyContinue"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        cleanup_cmd,
    ];
    let Some(guest) = provider.as_guest() else {
        return;
    };
    let _ = guest
        .exec(backend_ref, POWERSHELL, &args, Some(Duration::from_secs(5)))
        .await;
}

/// Build the `(program, args)` invocation for a non-interactive QGA command.
pub(crate) fn build_direct_invocation(
    command: &str,
    args: &[String],
    shell: Option<ExecShell>,
) -> (String, Vec<String>) {
    match shell {
        None => (command.to_owned(), args.to_vec()),
        Some(ExecShell::Sh) => ("/bin/sh".into(), vec!["-lc".into(), command.to_owned()]),
        Some(ExecShell::Cmd) => (
            CMD_EXE.into(),
            vec!["/d".into(), "/s".into(), "/c".into(), command.to_owned()],
        ),
        Some(ExecShell::PowerShell) => (
            POWERSHELL.into(),
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-OutputFormat".into(),
                "Text".into(),
                "-Command".into(),
                format!("{POWERSHELL_CLEAN_PRELUDE}{command}"),
            ],
        ),
    }
}

/// Run a command inside a running guest — either directly via QGA (`interactive = false`) or inside
/// the active logged-in desktop session (`interactive = true`).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit guest command parameters keep direct vs interactive dispatch clear"
)]
pub(crate) async fn run_guest_command(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    command: &str,
    args: &[String],
    shell: Option<ExecShell>,
    interactive: bool,
    timeout: Duration,
) -> LabResult<ExecOutput> {
    if !interactive {
        let (program, argv) = build_direct_invocation(command, args, shell);
        let mut out = provider
            .require_guest()?
            .exec(&m.backend_ref, &program, &argv, Some(timeout))
            .await?;
        if shell == Some(ExecShell::PowerShell) {
            out.stderr = clean_powershell_stderr(&out.stderr);
        }
        return Ok(out);
    }

    let payload = match shell {
        Some(sh) => GuestPayload::Shell { shell: sh, command },
        None => GuestPayload::Direct {
            program: command,
            args,
        },
    };
    let user = resolve_guest_username(st, m.id).await;
    run_interactive_payload(m, provider, &user, payload, timeout).await
}

/// Run a shell script inside the active logged-in desktop session of the guest's user.
///
/// Reusable helper for interactive desktop endpoints (`guest_exec(interactive: true)`, UI tree
/// inspection, clipboard operations, etc.).
pub(crate) async fn run_interactive_script(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    shell: ExecShell,
    script: &str,
    timeout: Duration,
) -> LabResult<ExecOutput> {
    let user = resolve_guest_username(st, m.id).await;
    run_interactive_payload(
        m,
        provider,
        &user,
        GuestPayload::Shell {
            shell,
            command: script,
        },
        timeout,
    )
    .await
}

async fn run_interactive_payload(
    m: &Machine,
    provider: &dyn Provider,
    user: &str,
    payload: GuestPayload<'_>,
    timeout: Duration,
) -> LabResult<ExecOutput> {
    let run_id = Uuid::new_v4().simple().to_string();
    let scrub_ps = matches!(
        payload,
        GuestPayload::Shell {
            shell: ExecShell::PowerShell,
            ..
        }
    );

    match m.os {
        OsFamily::Windows => {
            let timeout_secs = timeout.as_secs().max(1);
            let wrapper_path = windows_interactive_wrapper_path(&run_id);
            let script = build_windows_interactive_script(user, &run_id, payload, timeout_secs);
            stage_windows_ps1(provider, &m.backend_ref, &wrapper_path, &script).await?;
            let argv = vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-OutputFormat".into(),
                "Text".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-File".into(),
                wrapper_path.clone(),
            ];
            // Give the outer SYSTEM waiter slightly more headroom than the inner task timeout so
            // its `finally` block can always clean up the scheduled task and temp files.
            let outer_timeout = timeout + Duration::from_secs(15);
            let out = match provider
                .require_guest()?
                .exec(&m.backend_ref, POWERSHELL, &argv, Some(outer_timeout))
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    cleanup_windows_interactive_files(
                        provider,
                        &m.backend_ref,
                        &run_id,
                        &wrapper_path,
                    )
                    .await;
                    return Err(err);
                }
            };
            parse_windows_interactive_output(user, timeout_secs, &out, scrub_ps)
        }
        OsFamily::Linux => {
            let script = build_linux_interactive_script(user, &run_id, payload);
            let argv = vec!["-c".into(), script];
            let out = provider
                .require_guest()?
                .exec(&m.backend_ref, "/bin/sh", &argv, Some(timeout))
                .await?;
            if out.exit_code == NO_SESSION_EXIT_CODE && out.stdout.contains(NO_SESSION_MARKER) {
                return Err(no_active_desktop_error(user));
            }
            Ok(out)
        }
        OsFamily::MacOs => {
            // `tart-guest-agent` runs as a LaunchAgent inside the logged-in `admin` Aqua GUI
            // session, so direct `provider.exec` already executes interactively.
            let (program, argv) = match payload {
                GuestPayload::Shell { shell, command } => {
                    build_direct_invocation(command, &[], Some(shell))
                }
                GuestPayload::Direct { program, args } => {
                    build_direct_invocation(program, args, None)
                }
            };
            provider
                .require_guest()?
                .exec(&m.backend_ref, &program, &argv, Some(timeout))
                .await
        }
    }
}

fn no_active_desktop_error(user: &str) -> LabError {
    LabError::conflict(
        format!("No active desktop session for {user}"),
        Some("Call guest_unlock (or sign into the console desktop) first."),
    )
}

/// Build the SYSTEM-level PowerShell wrapper script that launches `payload` inside `user`'s active
/// interactive Windows desktop session via a transient Scheduled Task, waits up to `timeout_secs`,
/// captures `stdout`, `stderr`, and `exit_code`, and always cleans up the task and temp files in `finally`.
pub(crate) fn build_windows_interactive_script(
    user: &str,
    run_id: &str,
    payload: GuestPayload<'_>,
    timeout_secs: u64,
) -> String {
    let run_dir = windows_interactive_run_dir(run_id);
    let wrapper_path = windows_interactive_wrapper_path(run_id);
    let (payload_ext, payload_b64, exec_block) = match payload {
        GuestPayload::Shell {
            shell: ExecShell::PowerShell,
            command,
        } => {
            let body = format!("{POWERSHELL_CLEAN_PRELUDE}{command}\r\n");
            let b64 = B64.encode(ps1_utf8_bom_bytes(&body));
            let exec = "\
$psi.FileName = 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'
$psi.Arguments = \"-NoProfile -NonInteractive -OutputFormat Text -ExecutionPolicy Bypass -File `\"$payloadPath`\"\""
                .to_owned();
            ("ps1", b64, exec)
        }
        GuestPayload::Shell {
            shell: ExecShell::Cmd,
            command,
        } => {
            let body = format!("@echo off\r\n{command}\r\n");
            let b64 = B64.encode(body.as_bytes());
            let exec = "\
$psi.FileName = 'C:\\Windows\\System32\\cmd.exe'
$psi.Arguments = \"/d /s /c `\"$payloadPath`\"\""
                .to_owned();
            ("cmd", b64, exec)
        }
        GuestPayload::Shell {
            shell: ExecShell::Sh,
            ..
        } => unreachable!("sh is rejected for Windows before reaching interactive runner"),
        GuestPayload::Direct { program, args } => {
            let spec = serde_json::json!({ "program": program, "args": args }).to_string();
            let b64 = B64.encode(spec.as_bytes());
            let exec = "\
$spec = Get-Content -Path $payloadPath -Raw -Encoding UTF8 | ConvertFrom-Json
$psi.FileName = [string]$spec.program
$escaped = @()
foreach ($a in @($spec.args)) {
    $s = [string]$a
    if ($s -eq '' -or $s -match '[\\s\"]') {
        $s = '\"' + ($s -replace '(\\\\*)\"', '$1$1\\\"' -replace '(\\\\+)$', '$1$1') + '\"'
    }
    $escaped += $s
}
$psi.Arguments = ($escaped -join ' ')"
                .to_owned();
            ("json", b64, exec)
        }
    };

    let encoding_block = if matches!(
        payload,
        GuestPayload::Shell {
            shell: ExecShell::PowerShell,
            ..
        }
    ) {
        "\n    $psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)\n    $psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)"
    } else {
        ""
    };

    let runner_script = format!(
        r#"$ErrorActionPreference = 'Continue'
$runDir = '{run_dir}'
$payloadPath = "$runDir\payload.{payload_ext}"
$outPath = "$runDir\out"
$errPath = "$runDir\err"
$rcPath = "$runDir\rc"
$donePath = "$runDir\done"
$rc = 1
try {{
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    {exec_block}
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true{encoding_block}
    $psi.CreateNoWindow = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $proc.WaitForExit()
    $rc = $proc.ExitCode
    [IO.File]::WriteAllText($outPath, $outTask.GetAwaiter().GetResult(), [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText($errPath, $errTask.GetAwaiter().GetResult(), [Text.UTF8Encoding]::new($false))
}} catch {{
    [IO.File]::WriteAllText($errPath, $_.Exception.Message, [Text.UTF8Encoding]::new($false))
    $rc = 1
}} finally {{
    [IO.File]::WriteAllText($rcPath, [string]$rc, [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText($donePath, 'done', [Text.UTF8Encoding]::new($false))
}}
"#
    );
    let runner_b64 = B64.encode(ps1_utf8_bom_bytes(&runner_script));
    let task_limit = timeout_secs + 30;

    format!(
        r#"$ErrorActionPreference = 'Stop'
$user = '{user}'
$runDir = '{run_dir}'
$wrapperPath = '{wrapper_path}'
$taskName = 'TestlabIx-{run_id}'
$payloadPath = "$runDir\payload.{payload_ext}"
$runnerPath = "$runDir\run.ps1"
$outPath = "$runDir\out"
$errPath = "$runDir\err"
$rcPath = "$runDir\rc"
$donePath = "$runDir\done"
$taskRegistered = $false

try {{
    $hasActive = $false
    try {{
        foreach ($line in (& quser.exe 2>$null)) {{
            if ($line -match '^\s*>?(\S+)\s+(\S+)\s+(\d+)\s+Active\b' -and $Matches[1] -ieq $user) {{
                $hasActive = $true
                break
            }}
        }}
    }} catch {{}}
    if (-not $hasActive) {{
        $hasExplorer = @(Get-Process -Name explorer -ErrorAction SilentlyContinue).Count -gt 0
        $hasLogonUI = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue).Count -gt 0
        if ($hasExplorer -and -not $hasLogonUI) {{ $hasActive = $true }}
    }}
    if (-not $hasActive) {{
        Write-Output '{NO_SESSION_MARKER}'
        exit {NO_SESSION_EXIT_CODE}
    }}

    # Fast path: if an opt-in user-session named-pipe helper (\\.\pipe\{WIN_INTERACTIVE_PIPE_NAME})
    # is listening inside the guest, dispatch through it to avoid Scheduled Task spawn latency.
    # Any connection or protocol error falls through transparently to the transient Scheduled Task.
    # Runs inside the outer try/finally so an early `exit 0` still removes `$wrapperPath`.
    try {{
        $pipe = New-Object System.IO.Pipes.NamedPipeClientStream('.', '{WIN_INTERACTIVE_PIPE_NAME}', [System.IO.Pipes.PipeDirection]::InOut)
        try {{
            $pipe.Connect(150)
            $utf8 = [Text.UTF8Encoding]::new($false)
            $writer = New-Object System.IO.StreamWriter($pipe, $utf8, 4096, $true)
            $writer.AutoFlush = $true
            $reader = New-Object System.IO.StreamReader($pipe, $utf8, $false, 4096, $true)
            $pipeReq = [ordered]@{{
                run_id = '{run_id}'
                user = $user
                kind = '{payload_ext}'
                payload_b64 = '{payload_b64}'
                timeout_secs = {timeout_secs}
            }} | ConvertTo-Json -Compress
            $writer.WriteLine($pipeReq)
            $pipeLine = $reader.ReadLine()
            if (-not [string]::IsNullOrWhiteSpace($pipeLine)) {{
                $parsedPipe = $pipeLine | ConvertFrom-Json
                if ($null -ne $parsedPipe.exit_code -and $null -ne $parsedPipe.timed_out) {{
                    Write-Output ('{WIN_IX_RESULT_PREFIX}' + $pipeLine.Trim())
                    exit 0
                }}
            }}
        }} finally {{
            $pipe.Dispose()
        }}
    }} catch {{}}

    New-Item -ItemType Directory -Path $runDir -Force | Out-Null
    try {{
        & 'C:\Windows\System32\icacls.exe' $runDir /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' 2>$null | Out-Null
    }} catch {{}}
    try {{
        & 'C:\Windows\System32\icacls.exe' $runDir /grant ($user + ':(OI)(CI)F') 2>$null | Out-Null
    }} catch {{}}

    [IO.File]::WriteAllBytes($payloadPath, [Convert]::FromBase64String('{payload_b64}'))
    [IO.File]::WriteAllBytes($runnerPath, [Convert]::FromBase64String('{runner_b64}'))
    $action = New-ScheduledTaskAction -Execute 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -Argument "-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$runnerPath`""
    $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds {task_limit})
    $taskRegistered = $true
    Register-ScheduledTask -TaskName $taskName -Action $action -Principal $principal -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName $taskName

    $sw = [Diagnostics.Stopwatch]::StartNew()
    $timedOut = $true
    while ($sw.Elapsed.TotalSeconds -lt {timeout_secs}) {{
        if (Test-Path $donePath) {{
            $timedOut = $false
            break
        }}
        Start-Sleep -Milliseconds 100
    }}
    if ($timedOut) {{
        Stop-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    }}
    $rc = if (Test-Path $rcPath) {{ [int](Get-Content -Path $rcPath -Raw).Trim() }} else {{ -1 }}
    $outB64 = if (Test-Path $outPath) {{ [Convert]::ToBase64String([IO.File]::ReadAllBytes($outPath)) }} else {{ '' }}
    $errB64 = if (Test-Path $errPath) {{ [Convert]::ToBase64String([IO.File]::ReadAllBytes($errPath)) }} else {{ '' }}
    $obj = [ordered]@{{
        timed_out = $timedOut
        exit_code = $rc
        stdout_b64 = $outB64
        stderr_b64 = $errB64
    }}
    Write-Output ('{WIN_IX_RESULT_PREFIX}' + ($obj | ConvertTo-Json -Compress))
}} finally {{
    if ($taskRegistered) {{
        Unregister-ScheduledTask -TaskName $taskName -Confirm:$false -ErrorAction SilentlyContinue
    }}
    Remove-Item -LiteralPath $runDir -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $wrapperPath -Force -ErrorAction SilentlyContinue
}}
"#
    )
}

#[derive(Deserialize)]
struct WinInteractiveResult {
    timed_out: bool,
    exit_code: i32,
    stdout_b64: String,
    stderr_b64: String,
}

fn parse_windows_interactive_output(
    user: &str,
    timeout_secs: u64,
    out: &ExecOutput,
    scrub_ps_stderr: bool,
) -> LabResult<ExecOutput> {
    if out.exit_code == NO_SESSION_EXIT_CODE && out.stdout.contains(NO_SESSION_MARKER) {
        return Err(no_active_desktop_error(user));
    }
    let Some(json_line) = out
        .stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(WIN_IX_RESULT_PREFIX))
    else {
        let detail = clean_powershell_stderr(&out.stderr);
        let msg = if detail.trim().is_empty() {
            format!(
                "Interactive desktop execution failed (wrapper exit {})",
                out.exit_code
            )
        } else {
            format!("Interactive desktop execution failed: {}", detail.trim())
        };
        return Err(LabError::backend(
            msg,
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    let parsed: WinInteractiveResult = serde_json::from_str(json_line).map_err(|e| {
        LabError::backend(
            format!("Unreadable interactive execution result from guest: {e}"),
            None,
        )
    })?;
    if parsed.timed_out {
        return Err(LabError::backend(
            format!(
                "Interactive command was still running in {user}'s desktop after {timeout_secs}s"
            ),
            Some(
                "Increase timeout_secs, or launch long-lived GUI applications detached (e.g. Start-Process).",
            ),
        ));
    }
    let stdout = B64
        .decode(&parsed.stdout_b64)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let mut stderr = B64
        .decode(&parsed.stderr_b64)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    if scrub_ps_stderr {
        stderr = clean_powershell_stderr(&stderr);
    }
    Ok(ExecOutput {
        exit_code: parsed.exit_code,
        stdout,
        stderr,
    })
}

/// Shell-escape a single POSIX shell word using single quotes.
fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Build the root-level POSIX `/bin/sh` wrapper script that discovers `user`'s active graphical
/// session (`DISPLAY`, `XAUTHORITY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`,
/// `XDG_RUNTIME_DIR`) and executes `payload` as `user` with automatic temp-file cleanup.
pub(crate) fn build_linux_interactive_script(
    user: &str,
    run_id: &str,
    payload: GuestPayload<'_>,
) -> String {
    let inner_script = match payload {
        GuestPayload::Shell { command, .. } => format!("{command}\n"),
        GuestPayload::Direct { program, args } => {
            let mut words = Vec::with_capacity(args.len() + 1);
            words.push(posix_single_quote(program));
            for a in args {
                words.push(posix_single_quote(a));
            }
            format!("exec {}\n", words.join(" "))
        }
    };
    let payload_b64 = B64.encode(inner_script.as_bytes());

    format!(
        r#"set -u
USER_NAME='{user}'
UID_NUM=$(id -u "$USER_NAME" 2>/dev/null) || {{ printf '{NO_SESSION_MARKER}\n'; exit {NO_SESSION_EXIT_CODE}; }}
RUNTIME_DIR="/run/user/$UID_NUM"
DISP=''
XAUTH=''
WDISP=''
DBUS_ADDR=''
if [ -S "$RUNTIME_DIR/bus" ]; then
  DBUS_ADDR="unix:path=$RUNTIME_DIR/bus"
fi
for s in "$RUNTIME_DIR"/wayland-*; do
  if [ -S "$s" ]; then
    WDISP=$(basename "$s")
    break
  fi
done
SESSION_FOUND=0
for sid in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{{print $1}}'); do
  SUser=''; SType=''; SState=''; SLocked=''; SClass=''; SDisp=''; SLeader=''
  for kv in $(loginctl show-session "$sid" -p Name -p Type -p State -p LockedHint -p Class -p Display -p Leader 2>/dev/null); do
    case "$kv" in
      Name=*) SUser="${{kv#Name=}}" ;;
      Type=*) SType="${{kv#Type=}}" ;;
      State=*) SState="${{kv#State=}}" ;;
      LockedHint=*) SLocked="${{kv#LockedHint=}}" ;;
      Class=*) SClass="${{kv#Class=}}" ;;
      Display=*) SDisp="${{kv#Display=}}" ;;
      Leader=*) SLeader="${{kv#Leader=}}" ;;
    esac
  done
  if [ "$SUser" = "$USER_NAME" ] && [ "$SClass" = "user" ] && [ "$SState" = "active" ] && [ "$SLocked" = "no" ] && {{ [ "$SType" = "x11" ] || [ "$SType" = "wayland" ]; }}; then
    SESSION_FOUND=1
    if [ -n "$SDisp" ] && [ -z "$DISP" ]; then DISP="$SDisp"; fi
    if [ -n "$SLeader" ] && [ -r "/proc/$SLeader/environ" ]; then
      while IFS= read -r entry; do
        case "$entry" in
          DISPLAY=*) [ -z "$DISP" ] && DISP="${{entry#DISPLAY=}}" ;;
          XAUTHORITY=*) [ -z "$XAUTH" ] && XAUTH="${{entry#XAUTHORITY=}}" ;;
          WAYLAND_DISPLAY=*) [ -z "$WDISP" ] && WDISP="${{entry#WAYLAND_DISPLAY=}}" ;;
          DBUS_SESSION_BUS_ADDRESS=*) [ -z "$DBUS_ADDR" ] && DBUS_ADDR="${{entry#DBUS_SESSION_BUS_ADDRESS=}}" ;;
        esac
      done <<EOF
$(tr '\0' '\n' < "/proc/$SLeader/environ" 2>/dev/null)
EOF
    fi
    break
  fi
done
if [ -z "$DISP" ] || [ -z "$XAUTH" ] || [ -z "$WDISP" ]; then
  for pid in $(pgrep -u "$UID_NUM" 2>/dev/null); do
    [ -r "/proc/$pid/environ" ] || continue
    while IFS= read -r entry; do
      case "$entry" in
        DISPLAY=*) [ -z "$DISP" ] && DISP="${{entry#DISPLAY=}}" ;;
        XAUTHORITY=*) [ -z "$XAUTH" ] && XAUTH="${{entry#XAUTHORITY=}}" ;;
        WAYLAND_DISPLAY=*) [ -z "$WDISP" ] && WDISP="${{entry#WAYLAND_DISPLAY=}}" ;;
        DBUS_SESSION_BUS_ADDRESS=*) [ -z "$DBUS_ADDR" ] && DBUS_ADDR="${{entry#DBUS_SESSION_BUS_ADDRESS=}}" ;;
      esac
    done <<EOF
$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null)
EOF
    if [ -n "$DISP" ] && [ -n "$XAUTH" ]; then break; fi
  done
fi
if [ -z "$DISP" ] && [ -z "$WDISP" ]; then
  printf '{NO_SESSION_MARKER}\n'
  exit {NO_SESSION_EXIT_CODE}
fi
if [ "$SESSION_FOUND" -eq 0 ] && [ ! -d "$RUNTIME_DIR" ]; then
  printf '{NO_SESSION_MARKER}\n'
  exit {NO_SESSION_EXIT_CODE}
fi
PAYLOAD="/tmp/testlab-ix-{run_id}.sh"
trap 'rm -f "$PAYLOAD"' EXIT
printf '%s' '{payload_b64}' | base64 -d > "$PAYLOAD"
chown "$UID_NUM" "$PAYLOAD"
chmod 0700 "$PAYLOAD"
set -- "XDG_RUNTIME_DIR=$RUNTIME_DIR"
[ -n "$DISP" ] && set -- "$@" "DISPLAY=$DISP"
[ -n "$XAUTH" ] && set -- "$@" "XAUTHORITY=$XAUTH"
[ -n "$WDISP" ] && set -- "$@" "WAYLAND_DISPLAY=$WDISP"
[ -n "$DBUS_ADDR" ] && set -- "$@" "DBUS_SESSION_BUS_ADDRESS=$DBUS_ADDR"
if command -v runuser >/dev/null 2>&1; then
  runuser -u "$USER_NAME" -- env "$@" /bin/sh "$PAYLOAD"
else
  XDG_RUNTIME_DIR="$RUNTIME_DIR" DISPLAY="$DISP" XAUTHORITY="$XAUTH" WAYLAND_DISPLAY="$WDISP" DBUS_SESSION_BUS_ADDRESS="$DBUS_ADDR" \
    su -m -s /bin/sh "$USER_NAME" -c "/bin/sh '$PAYLOAD'"
fi
"#
    )
}

/// Strip PowerShell `#< CLIXML` wrappers and `NativeCommandError` boilerplate from `stderr`,
/// leaving clean human-readable plain text while preserving actual error messages.
pub(crate) fn clean_powershell_stderr(raw: &str) -> String {
    let text = if raw.contains("#< CLIXML") || raw.trim_start().starts_with("<Objs ") {
        strip_clixml(raw)
    } else {
        raw.to_owned()
    };
    strip_native_command_error_noise(&text)
}

fn strip_clixml(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;

    // Preserve any non-CLIXML text before `#< CLIXML` or `<Objs`.
    if let Some(pos) = rest.find("#< CLIXML") {
        let before = rest[..pos].trim_end_matches(['\r', '\n']);
        if !before.is_empty() {
            out.push_str(before);
            out.push('\n');
        }
        rest = &rest[pos + "#< CLIXML".len()..];
    }

    // Extract every `<S ...>...</S>` text node inside the CLIXML payload.
    let mut extracted_any = false;
    let mut cursor = rest;
    while let Some(start_tag) = cursor.find("<S ") {
        let after_start = &cursor[start_tag + 3..];
        let Some(tag_end) = after_start.find('>') else {
            break;
        };
        let body_start = &after_start[tag_end + 1..];
        let Some(close_idx) = body_start.find("</S>") else {
            break;
        };
        let content = &body_start[..close_idx];
        out.push_str(&unescape_clixml_text(content));
        extracted_any = true;
        cursor = &body_start[close_idx + "</S>".len()..];
    }

    if !extracted_any {
        return raw.to_owned();
    }
    out
}

fn unescape_clixml_text(s: &str) -> String {
    // PowerShell CLIXML encodes control characters as `_xHHHH_` and standard XML entities.
    let s = s
        .replace("_x000D__x000A_", "\n")
        .replace("_x000A_", "\n")
        .replace("_x000D_", "\r")
        .replace("_x0009_", "\t");
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Remove PowerShell's verbose `NativeCommandError` stack-frame lines when a native binary
/// (`quser.exe`, `sc.exe`, `git.exe`, etc.) wrote to stderr, leaving the binary's own messages.
fn strip_native_command_error_noise(text: &str) -> String {
    if !text.contains("FullyQualifiedErrorId : NativeCommandError")
        && !text.contains("FullyQualifiedErrorId : NativeCommandErrorMessage")
    {
        return text.to_owned();
    }

    let mut kept: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("At line:")
            || trimmed.starts_with("+ CategoryInfo")
            || trimmed.starts_with("+ FullyQualifiedErrorId : NativeCommandError")
            || (trimmed.starts_with("+ ")
                && i > 0
                && (lines[i - 1].trim().starts_with("At line:")
                    || lines[i - 1].trim().starts_with("+ ")))
            || (trimmed.starts_with("+ ~") && trimmed.chars().all(|c| matches!(c, '+' | '~' | ' ')))
        {
            i += 1;
            continue;
        }
        kept.push(lines[i].trim_end_matches('\r'));
        i += 1;
    }

    // Drop trailing blank lines introduced by removed boilerplate blocks.
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    if kept.is_empty() {
        String::new()
    } else {
        let mut joined = kept.join("\n");
        if text.ends_with('\n') {
            joined.push('\n');
        }
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_powershell_stderr_strips_clixml_and_native_command_error_noise() {
        let raw = "#< CLIXML\r\n<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\
<S S=\"Error\">quser.exe : No User exists for *_x000D__x000A_</S>\
<S S=\"Error\">At line:1 char:1_x000D__x000A_</S>\
<S S=\"Error\">+ quser.exe_x000D__x000A_</S>\
<S S=\"Error\">+ ~~~~~~~~~_x000D__x000A_</S>\
<S S=\"Error\">    + CategoryInfo          : NotSpecified: (No User exists for *:String) [], RemoteException_x000D__x000A_</S>\
<S S=\"Error\">    + FullyQualifiedErrorId : NativeCommandError_x000D__x000A_</S>\
<S S=\"Error\"> _x000D__x000A_</S>\
</Objs>";
        assert_eq!(
            clean_powershell_stderr(raw),
            "quser.exe : No User exists for *\n"
        );
    }

    #[test]
    fn clean_powershell_stderr_unescapes_xml_entities_and_preserves_script_errors() {
        let raw = "#< CLIXML\n<Objs Version=\"1.1.0.1\">\
<S S=\"Error\">Write-Error: expected &lt;value&gt; &amp; &quot;quoted&quot;_x000D__x000A_</S>\
</Objs>";
        assert_eq!(
            clean_powershell_stderr(raw),
            "Write-Error: expected <value> & \"quoted\"\n"
        );
    }

    #[test]
    fn clean_powershell_stderr_strips_plain_text_native_command_error() {
        let raw = "git.exe : fatal: not a git repository\n\
At line:1 char:1\n\
+ git.exe status\n\
+ ~~~~~~~~~~~~~~\n\
    + CategoryInfo          : NotSpecified: (fatal: not a git repository:String) [], RemoteException\n\
    + FullyQualifiedErrorId : NativeCommandError\n\
\n";
        assert_eq!(
            clean_powershell_stderr(raw),
            "git.exe : fatal: not a git repository\n"
        );
    }

    #[test]
    fn clean_powershell_stderr_passes_plain_stderr_through_unchanged() {
        assert_eq!(
            clean_powershell_stderr("plain warning\n"),
            "plain warning\n"
        );
        assert_eq!(clean_powershell_stderr(""), "");
    }

    #[test]
    fn interactive_scripts_safely_encode_untrusted_commands_and_clean_up() {
        let tricky = "echo \"hello 'world' $(whoami) `id` $env:TEMP café 日本語\"; exit 0";
        let win = build_windows_interactive_script(
            "labadmin",
            "0123456789abcdef",
            GuestPayload::Shell {
                shell: ExecShell::PowerShell,
                command: tricky,
            },
            30,
        );
        // Raw command must never be interpolated directly into the outer script.
        assert!(!win.contains("$(whoami)"));
        assert!(win.contains("NamedPipeClientStream('.', 'testlab-interactive'"));
        assert!(win.contains(
            "New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest"
        ));
        assert!(win.contains("Unregister-ScheduledTask -TaskName $taskName"));
        assert!(win.contains("Remove-Item -LiteralPath $runDir -Recurse -Force"));
        assert!(win.contains("Remove-Item -LiteralPath $wrapperPath -Force"));
        assert!(win.contains("icacls.exe"));
        assert!(win.contains("'*S-1-5-18:(OI)(CI)F'"));
        assert!(win.contains("'*S-1-5-32-544:(OI)(CI)F'"));
        assert!(win.contains("($user + ':(OI)(CI)F')"));
        assert!(win.contains(NO_SESSION_MARKER));

        // Both the NO_SESSION check and the named-pipe fast path must sit inside the outer
        // `try { ... } finally { ... }` so early exits still delete the staged wrapper `.ps1`.
        let try_pos = win.find("try {").expect("outer try block");
        let no_session_pos = win.find(NO_SESSION_MARKER).expect("NO_SESSION_MARKER");
        let pipe_pos = win
            .find("NamedPipeClientStream")
            .expect("named-pipe fast path");
        let finally_pos = win.rfind("finally {").expect("outer finally block");
        assert!(try_pos < no_session_pos && no_session_pos < pipe_pos && pipe_pos < finally_pos);

        // Decoded inner PowerShell payload and inner runner both start with UTF-8 BOM for PS 5.1.
        let b64_payload = extract_b64_arg(&win, "$payloadPath");
        let decoded_payload = B64.decode(b64_payload).expect("payload base64");
        assert!(decoded_payload.starts_with(UTF8_BOM));
        let payload_text = std::str::from_utf8(&decoded_payload[3..]).expect("UTF-8 payload");
        assert!(payload_text.contains(tricky));
        assert!(
            payload_text.contains(
                "try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}"
            ),
            "PS payload must set [Console]::OutputEncoding safely: {payload_text}"
        );
        assert!(
            payload_text.contains("$OutputEncoding = [Text.UTF8Encoding]::new($false)"),
            "PS payload must set $OutputEncoding to UTF-8: {payload_text}"
        );

        let b64_runner = extract_b64_arg(&win, "$runnerPath");
        let decoded_runner = B64.decode(b64_runner).expect("runner base64");
        assert!(decoded_runner.starts_with(UTF8_BOM));
        let runner_text = std::str::from_utf8(&decoded_runner[3..]).expect("UTF-8 runner");
        assert!(
            runner_text.contains("$psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)"),
            "PS interactive runner must set StandardOutputEncoding to UTF-8: {runner_text}"
        );
        assert!(
            runner_text.contains("$psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)"),
            "PS interactive runner must set StandardErrorEncoding to UTF-8: {runner_text}"
        );

        // Cmd payloads must NOT include a UTF-8 BOM (cmd.exe rejects BOMs) or force PS UTF-8 PSI encoding.
        let win_cmd = build_windows_interactive_script(
            "labadmin",
            "0123456789abcdef",
            GuestPayload::Shell {
                shell: ExecShell::Cmd,
                command: "echo hi",
            },
            30,
        );
        let cmd_bytes = B64
            .decode(extract_b64_arg(&win_cmd, "$payloadPath"))
            .expect("cmd payload base64");
        assert!(!cmd_bytes.starts_with(UTF8_BOM));
        assert!(cmd_bytes.starts_with(b"@echo off\r\n"));
        let cmd_runner_bytes = B64
            .decode(extract_b64_arg(&win_cmd, "$runnerPath"))
            .expect("cmd runner base64");
        let cmd_runner = std::str::from_utf8(&cmd_runner_bytes[3..]).expect("UTF-8 cmd runner");
        assert!(!cmd_runner.contains("StandardOutputEncoding"));
        assert!(!cmd_runner.contains("StandardErrorEncoding"));

        let lin = build_linux_interactive_script(
            "labadmin",
            "0123456789abcdef",
            GuestPayload::Shell {
                shell: ExecShell::Sh,
                command: tricky,
            },
        );
        assert!(!lin.contains("$(whoami)"));
        assert!(lin.contains("trap 'rm -f \"$PAYLOAD\"' EXIT"));
        assert!(lin.contains("WAYLAND_DISPLAY"));
        assert!(lin.contains("XAUTHORITY"));
        assert!(lin.contains(NO_SESSION_MARKER));
    }

    fn extract_b64_arg<'a>(script: &'a str, target_var: &str) -> &'a str {
        let needle =
            format!("[IO.File]::WriteAllBytes({target_var}, [Convert]::FromBase64String('");
        let start = script.find(&needle).expect("WriteAllBytes call") + needle.len();
        let end = script[start..].find("'))").expect("closing base64 quote");
        &script[start..start + end]
    }

    fn fake_windows_machine(backend_ref: &str) -> Machine {
        let now = time::OffsetDateTime::now_utc();
        Machine {
            id: Uuid::new_v4(),
            name: "win11-test".into(),
            owner_id: Uuid::new_v4(),
            owner_login: "alice@example.com".into(),
            os: OsFamily::Windows,
            os_variant: "win11-24h2".into(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "local".into(),
            backend_ref: backend_ref.into(),
            state: lab_core::MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 80,
            },
            packs: Vec::new(),
            ip_address: None,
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
        }
    }

    fn windows_command_line_len(program: &str, args: &[String]) -> usize {
        program.len() + args.iter().map(|a| 1 + a.len()).sum::<usize>()
    }

    #[tokio::test]
    async fn run_interactive_payload_stages_bom_ps1_and_executes_via_file_flag() {
        let provider = std::sync::Arc::new(crate::fake::FakeProvider::new());
        let machine = fake_windows_machine("vm-win11");
        provider.add_ours(
            &machine.backend_ref,
            lab_core::MachineState::Running,
            machine.resources.clone(),
        );

        let provider_for_handler = std::sync::Arc::clone(&provider);
        *provider.exec_handler.lock().unwrap() = Some(std::sync::Arc::new(move |prog, args| {
            assert_eq!(prog, POWERSHELL);
            assert!(
                !args.iter().any(|a| a == "-EncodedCommand"),
                "must not use -EncodedCommand: {args:?}"
            );
            assert!(args.windows(2).any(|w| w == ["-ExecutionPolicy", "Bypass"]));
            let file_idx = args.iter().position(|a| a == "-File").expect("-File arg");
            let staged_path = &args[file_idx + 1];
            assert!(staged_path.starts_with(r"C:\Windows\Temp\testlab-ix-"));
            assert!(staged_path.ends_with("-wrap.ps1"));

            let staged = provider_for_handler
                .guest_files
                .lock()
                .unwrap()
                .get(staged_path)
                .cloned()
                .expect("wrapper file pushed before exec");
            assert!(staged.starts_with(UTF8_BOM), "wrapper must carry UTF-8 BOM");
            let script = std::str::from_utf8(&staged[3..]).expect("UTF-8 wrapper");
            assert!(script.contains("finally {"));
            assert!(script.contains("Remove-Item -LiteralPath $wrapperPath -Force"));

            let out = serde_json::json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": B64.encode("café — 日本語\n"),
                "stderr_b64": "",
            });
            Some(ExecOutput {
                exit_code: 0,
                stdout: format!("{WIN_IX_RESULT_PREFIX}{out}\n"),
                stderr: String::new(),
            })
        }));

        let unicode_cmd = "Write-Output 'café — 日本語'";
        let res = run_interactive_payload(
            &machine,
            provider.as_ref(),
            "labadmin",
            GuestPayload::Shell {
                shell: ExecShell::PowerShell,
                command: unicode_cmd,
            },
            Duration::from_secs(30),
        )
        .await
        .expect("interactive payload succeeds");
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "café — 日本語\n");

        // Verify the inner staged payload preserves the UTF-8 Unicode text with BOM.
        let pushes = provider.pushes.lock().unwrap().clone();
        assert_eq!(pushes.len(), 1);
        let staged_bytes = provider
            .guest_files
            .lock()
            .unwrap()
            .get(&pushes[0].1)
            .cloned()
            .expect("staged wrapper bytes");
        let wrapper = std::str::from_utf8(&staged_bytes[3..]).expect("wrapper UTF-8");
        let inner_bytes = B64
            .decode(extract_b64_arg(wrapper, "$payloadPath"))
            .expect("inner payload base64");
        assert!(inner_bytes.starts_with(UTF8_BOM));
        assert!(
            std::str::from_utf8(&inner_bytes[3..])
                .expect("inner UTF-8")
                .contains(unicode_cmd)
        );
    }

    #[tokio::test]
    async fn windows_interactive_ui_tree_and_large_payloads_stay_under_createprocessw_limit() {
        const CREATE_PROCESS_W_LIMIT: usize = 32_767;

        let ui_tree_script =
            super::super::ui_tree::windows::build_ui_tree_script(Some("Notepad"), 6, 500);
        let large_script = format!(
            "$data = '{}'\nWrite-Output $data.Length",
            "é".repeat(12_000)
        );
        assert!(
            large_script.len() > 20_000,
            "test payload must exceed 20 KB"
        );
        let max_clipboard_script =
            super::super::clipboard::build_windows_clipboard_set_script(&"é".repeat(32_768));

        for (label, script) in [
            ("ui_tree", ui_tree_script),
            ("large_24kb_unicode_script", large_script),
            ("max_64kib_clipboard_set", max_clipboard_script),
        ] {
            let provider = std::sync::Arc::new(crate::fake::FakeProvider::new());
            let machine = fake_windows_machine("vm-win11-large");
            provider.add_ours(
                &machine.backend_ref,
                lab_core::MachineState::Running,
                machine.resources.clone(),
            );
            *provider.exec_handler.lock().unwrap() = Some(std::sync::Arc::new(|_prog, _args| {
                let out = serde_json::json!({
                    "timed_out": false,
                    "exit_code": 0,
                    "stdout_b64": B64.encode("ok\n"),
                    "stderr_b64": "",
                });
                Some(ExecOutput {
                    exit_code: 0,
                    stdout: format!("{WIN_IX_RESULT_PREFIX}{out}\n"),
                    stderr: String::new(),
                })
            }));

            let res = run_interactive_payload(
                &machine,
                provider.as_ref(),
                "labadmin",
                GuestPayload::Shell {
                    shell: ExecShell::PowerShell,
                    command: &script,
                },
                Duration::from_secs(30),
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: interactive exec failed: {e}"));
            assert_eq!(res.exit_code, 0, "{label}");

            let execs = provider.execs.lock().unwrap().clone();
            assert_eq!(execs.len(), 1, "{label}: expected one QGA exec");
            let (_, prog, args) = &execs[0];
            assert!(
                !args.iter().any(|a| a == "-EncodedCommand"),
                "{label}: must not pass -EncodedCommand"
            );
            let outer_len = windows_command_line_len(prog, args);
            assert!(
                outer_len < CREATE_PROCESS_W_LIMIT,
                "{label}: outer command line exceeded CreateProcessW limit ({outer_len} chars)"
            );
            assert!(
                outer_len < 512,
                "{label}: outer command line unexpectedly long ({outer_len} chars)"
            );

            // Inspect the staged wrapper and inner runner command lines too.
            let pushes = provider.pushes.lock().unwrap().clone();
            assert_eq!(pushes.len(), 1, "{label}: expected one staged wrapper file");
            let raw = provider
                .guest_files
                .lock()
                .unwrap()
                .get(&pushes[0].1)
                .cloned()
                .expect("staged wrapper");
            assert!(raw.starts_with(UTF8_BOM), "{label}: wrapper missing BOM");
            let wrapper = std::str::from_utf8(&raw[3..]).expect("wrapper UTF-8");
            let task_action_line = wrapper
                .lines()
                .find(|l| l.contains("New-ScheduledTaskAction"))
                .expect("scheduled task action");
            assert!(
                task_action_line.len() < 512,
                "{label}: scheduled task action line too long ({})",
                task_action_line.len()
            );

            let runner_bytes = B64
                .decode(extract_b64_arg(wrapper, "$runnerPath"))
                .expect("runner base64");
            assert!(runner_bytes.starts_with(UTF8_BOM), "{label}: runner BOM");
            let runner = std::str::from_utf8(&runner_bytes[3..]).expect("runner UTF-8");
            let psi_args_line = runner
                .lines()
                .find(|l| l.contains("$psi.Arguments"))
                .expect("inner ProcessStartInfo arguments");
            assert!(
                psi_args_line.len() < 512,
                "{label}: inner ProcessStartInfo args line too long ({})",
                psi_args_line.len()
            );
        }
    }

    #[tokio::test]
    async fn windows_interactive_exec_failure_triggers_best_effort_cleanup() {
        let provider = std::sync::Arc::new(crate::fake::FakeProvider::new());
        let machine = fake_windows_machine("vm-win11-err");
        provider.add_ours(
            &machine.backend_ref,
            lab_core::MachineState::Running,
            machine.resources.clone(),
        );
        // First `exec` (the `-File` wrapper run) fails after `push_file` succeeds; second `exec`
        // (best-effort cleanup) succeeds and is recorded in `provider.execs`.
        *provider.fail_method.lock().unwrap() =
            Some(("exec".into(), "outer wait timed out".into()));

        let err = run_interactive_payload(
            &machine,
            provider.as_ref(),
            "labadmin",
            GuestPayload::Shell {
                shell: ExecShell::PowerShell,
                command: "Start-Sleep 999",
            },
            Duration::from_secs(5),
        )
        .await
        .expect_err("outer exec failure should propagate");
        assert!(err.to_string().contains("outer wait timed out"), "{err}");

        let pushes = provider.pushes.lock().unwrap().clone();
        assert_eq!(pushes.len(), 1);
        let staged_path = &pushes[0].1;

        let execs = provider.execs.lock().unwrap().clone();
        assert_eq!(execs.len(), 1, "best-effort cleanup exec should have run");
        let (_, prog, args) = &execs[0];
        assert_eq!(prog, POWERSHELL);
        assert!(windows_command_line_len(prog, args) < 1024);
        let cmd = args.last().expect("cleanup command");
        assert!(cmd.contains("Unregister-ScheduledTask"));
        assert!(cmd.contains(staged_path));
    }

    #[test]
    fn sanitize_guest_username_rejects_injection_characters() {
        assert_eq!(sanitize_guest_username(Some("labadmin")), "labadmin");
        assert_eq!(
            sanitize_guest_username(Some("alice.smith_1")),
            "alice.smith_1"
        );
        assert_eq!(
            sanitize_guest_username(Some("labadmin'; rm -rf / #")),
            "labadmin"
        );
        assert_eq!(sanitize_guest_username(None), "labadmin");
    }

    #[test]
    fn powershell_prelude_and_interactive_runner_preserve_utf8_cjk_and_emoji() {
        let cmd = "Write-Output '日本語 — café 🚀'";
        let (prog, argv) = build_direct_invocation(cmd, &[], Some(ExecShell::PowerShell));
        assert_eq!(prog, POWERSHELL);
        let invoked = argv.last().expect("powershell -Command argument");
        assert!(
            invoked.starts_with(POWERSHELL_CLEAN_PRELUDE),
            "direct PowerShell invocation must prepend UTF-8 prelude: {invoked}"
        );
        assert!(invoked.contains(
            "try { [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) } catch {}"
        ));
        assert!(invoked.contains("$OutputEncoding = [Text.UTF8Encoding]::new($false)"));
        assert!(invoked.ends_with(cmd));

        let win = build_windows_interactive_script(
            "labadmin",
            "abcdef0123456789",
            GuestPayload::Shell {
                shell: ExecShell::PowerShell,
                command: cmd,
            },
            30,
        );
        let payload_bytes = B64
            .decode(extract_b64_arg(&win, "$payloadPath"))
            .expect("payload base64");
        assert!(payload_bytes.starts_with(UTF8_BOM));
        let payload_text = std::str::from_utf8(&payload_bytes[3..]).expect("UTF-8 payload");
        assert!(payload_text.starts_with(POWERSHELL_CLEAN_PRELUDE));
        assert!(payload_text.contains("日本語 — café 🚀"));

        let runner_bytes = B64
            .decode(extract_b64_arg(&win, "$runnerPath"))
            .expect("runner base64");
        let runner_text = std::str::from_utf8(&runner_bytes[3..]).expect("UTF-8 runner");
        let redirect_err_pos = runner_text
            .find("$psi.RedirectStandardError = $true")
            .expect("RedirectStandardError");
        let stdout_enc_pos = runner_text
            .find("$psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)")
            .expect("StandardOutputEncoding");
        let stderr_enc_pos = runner_text
            .find("$psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)")
            .expect("StandardErrorEncoding");
        let start_pos = runner_text
            .find("[System.Diagnostics.Process]::Start($psi)")
            .expect("Process::Start");
        assert!(
            redirect_err_pos < stdout_enc_pos
                && stdout_enc_pos < stderr_enc_pos
                && stderr_enc_pos < start_pos
        );
    }
}
