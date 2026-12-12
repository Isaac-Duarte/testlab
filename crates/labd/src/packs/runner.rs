//! Ephemeral guest script execution engine (`GuestScriptRunner`, §9.3).
//!
//! Strictly layered above `Arc<dyn lab_core::Provider>` (`exec`, `push_file`, `pull_file`) with
//! zero coupling to `lab-libvirt` or `lab-tart`.
//!
//! Security & hygiene contract:
//! - Creates per-run guest dir (`/var/tmp/testlab-run-<uuid>/` mode `0700` on Linux/macOS;
//!   `C:\Windows\Temp\testlab-run-<uuid>\` locked via `icacls /inheritance:r /grant:r
//!   SYSTEM:(OI)(CI)F Administrators:(OI)(CI)F` **before** pushing any parameter/secret file).
//! - Pre-creates `$LAB_LOG_DIR` with locked permissions.
//! - Delivers parameters and secrets strictly via `0600` ephemeral files (`params.json`,
//!   `env.sh` / `env.ps1`), never in runner `guest-exec` argv.
//! - Wraps execution in `trap 'rm -rf "$RUN_DIR"' EXIT INT TERM` (POSIX) or
//!   `try { ... } finally { Remove-Item -Recurse -Force $RunDir }` (PowerShell), plus host-side
//!   best-effort cleanup on timeout or cancellation.
//! - Tees ANSI-stripped, scrubbed stdout/stderr to `$LAB_LOG_DIR/<hook>-output.log`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use lab_core::{LabError, LabResult, OsFamily, PackShell, Provider};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::scrub::{Scrub, strip_ansi};
use crate::error::internal;

/// Maximum bytes pulled from `$LAB_RESULT_FILE` (64 KiB + small slack, capped by caller).
const MAX_RESULT_FILE_BYTES: u64 = 128 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Optional artifact staged into `$RUN_DIR` and exported via `$LAB_ARTIFACT`.
#[derive(Debug, Clone)]
pub struct StagedArtifact {
    pub local_path: PathBuf,
    pub file_name: String,
    pub guest_cleanup: bool,
}

/// Complete specification for one guest script execution.
#[derive(Debug, Clone)]
pub struct ScriptRunSpec {
    pub backend_ref: String,
    pub os: OsFamily,
    pub shell: PackShell,
    /// Pack or runbook slug (used for `$LAB_LOG_DIR`).
    pub slug: String,
    /// Hook label used for `<hook>-output.log` (e.g. `"install"`, `"uninstall"`, `"action-restart"`).
    pub hook_name: String,
    pub script: String,
    /// Resolved parameter values keyed by `ParamDef::key` (exported as `LAB_PARAM_<UPPER>`).
    pub params: BTreeMap<String, String>,
    /// Resolved install option values keyed by `InstallOptionDef::key` (exported as `LAB_OPT_<UPPER>`).
    pub options: BTreeMap<String, String>,
    pub artifact: Option<StagedArtifact>,
    pub timeout: Duration,
    /// Write ANSI-stripped, scrubbed stdout/stderr to `$LAB_LOG_DIR/<hook>-output.log`.
    pub tee_to_log_dir: bool,
    /// Pull `$LAB_RESULT_FILE` back to the host before cleaning up outputs.
    pub want_result_file: bool,
    /// Prepare `$LAB_BUNDLE_DIR` and leave its output dir alive until caller pulls & cleans up.
    /// When `true`, caller is responsible for calling [`GuestScriptRunner::cleanup_dir`] on
    /// [`ScriptRunOutcome::bundle_dir`].
    pub want_bundle_dir: bool,
    pub cancellation: Option<CancellationToken>,
}

/// Result of one [`GuestScriptRunner::run`] invocation.
#[derive(Debug)]
pub struct ScriptRunOutcome {
    pub exit_code: i32,
    /// Scrubbed standard output.
    pub stdout: String,
    /// Scrubbed standard error.
    pub stderr: String,
    pub truncated: bool,
    /// Raw UTF-8 contents of `$LAB_RESULT_FILE` when `want_result_file = true` and the script wrote it.
    pub result_file: Option<String>,
    /// Guest path to `$LAB_BUNDLE_DIR` when `want_bundle_dir = true` (caller must clean up `out_dir`).
    pub bundle_dir: Option<String>,
    /// Ephemeral guest output directory containing `bundle_dir` (for host cleanup after bundle pull).
    pub out_dir: Option<String>,
}

/// Persistent per-pack log directory inside a guest (`$LAB_LOG_DIR`).
pub fn guest_log_dir(os: OsFamily, slug: &str) -> String {
    match os {
        OsFamily::Windows => format!(r"C:\Windows\Temp\testlab-packs\{slug}"),
        OsFamily::Linux | OsFamily::MacOs => format!("/var/tmp/testlab-packs/{slug}"),
    }
}

/// Provider-agnostic guest script runner.
pub struct GuestScriptRunner<'a> {
    provider: &'a Arc<dyn Provider>,
}

impl<'a> GuestScriptRunner<'a> {
    pub const fn new(provider: &'a Arc<dyn Provider>) -> Self {
        Self { provider }
    }

    /// Execute `spec` inside the guest with locked ephemeral secret delivery and guaranteed cleanup.
    pub async fn run(&self, spec: &ScriptRunSpec, scrub: &Scrub) -> LabResult<ScriptRunOutcome> {
        let run_id = Uuid::new_v4();
        let log_dir = guest_log_dir(spec.os, &spec.slug);
        let run_dir = match spec.os {
            OsFamily::Windows => format!(r"C:\Windows\Temp\testlab-run-{run_id}"),
            OsFamily::Linux | OsFamily::MacOs => format!("/var/tmp/testlab-run-{run_id}"),
        };
        let need_out_dir = spec.want_result_file || spec.want_bundle_dir;
        let out_dir = need_out_dir.then(|| match spec.os {
            OsFamily::Windows => format!(r"C:\Windows\Temp\testlab-out-{run_id}"),
            OsFamily::Linux | OsFamily::MacOs => format!("/var/tmp/testlab-out-{run_id}"),
        });

        let sep = if spec.os == OsFamily::Windows {
            "\\"
        } else {
            "/"
        };
        let is_ps = matches!(spec.shell, PackShell::Powershell | PackShell::Pwsh);
        let params_json_path = format!("{run_dir}{sep}params.json");
        let env_path = format!("{run_dir}{sep}{}", if is_ps { "env.ps1" } else { "env.sh" });
        let script_path = format!(
            "{run_dir}{sep}{}",
            if is_ps { "script.ps1" } else { "script.sh" }
        );
        let artifact_guest_path = spec
            .artifact
            .as_ref()
            .map(|a| format!("{run_dir}{sep}{}", a.file_name));

        let result_file_path = match &out_dir {
            Some(od) => format!("{od}{sep}result.json"),
            None => format!("{run_dir}{sep}result.json"),
        };
        let bundle_dir_path = match &out_dir {
            Some(od) => format!("{od}{sep}bundle"),
            None => format!("{run_dir}{sep}bundle"),
        };

        // Step 1: Pre-create $RUN_DIR, $LAB_LOG_DIR (and $OUT_DIR/$LAB_BUNDLE_DIR) with locked
        // permissions BEFORE pushing any parameters or secrets.
        self.prepare_dirs(
            &spec.backend_ref,
            spec.os,
            &run_dir,
            &log_dir,
            out_dir.as_deref(),
            spec.want_bundle_dir.then_some(bundle_dir_path.as_str()),
        )
        .await
        .map_err(|e| scrub.err(e))?;

        let exec_result = self
            .stage_and_execute(
                spec,
                scrub,
                &run_dir,
                &log_dir,
                &params_json_path,
                &env_path,
                &script_path,
                artifact_guest_path.as_deref(),
                &result_file_path,
                &bundle_dir_path,
                is_ps,
            )
            .await;

        let exec_out = match exec_result {
            Ok(out) => out,
            Err(e) => {
                // Host-side best-effort cleanup on failure/timeout/cancel.
                self.cleanup_dir(&spec.backend_ref, spec.os, &run_dir).await;
                if let Some(ref od) = out_dir {
                    self.cleanup_dir(&spec.backend_ref, spec.os, od).await;
                }
                return Err(scrub.err(e));
            }
        };

        // Always issue host-side best-effort cleanup for $RUN_DIR in case of signal/kill.
        self.cleanup_dir(&spec.backend_ref, spec.os, &run_dir).await;

        // Pull $LAB_RESULT_FILE if requested.
        let result_file = if spec.want_result_file {
            self.pull_text_optional(&spec.backend_ref, &result_file_path)
                .await
        } else {
            None
        };

        // Clean up $OUT_DIR immediately unless caller wants to pull $LAB_BUNDLE_DIR.
        let keep_out_dir = if spec.want_bundle_dir {
            out_dir.clone()
        } else {
            if let Some(ref od) = out_dir {
                self.cleanup_dir(&spec.backend_ref, spec.os, od).await;
            }
            None
        };

        let clean_stdout = scrub.text(&strip_ansi(&exec_out.stdout));
        let clean_stderr = scrub.text(&strip_ansi(&exec_out.stderr));

        // Tee ANSI-stripped, scrubbed output to `$LAB_LOG_DIR/<hook>-output.log` (best effort).
        if spec.tee_to_log_dir {
            let log_file = format!("{log_dir}{sep}{}-output.log", spec.hook_name);
            let mut combined = String::new();
            if !clean_stdout.is_empty() {
                combined.push_str(&clean_stdout);
                if !combined.ends_with('\n') {
                    combined.push('\n');
                }
            }
            if !clean_stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("--- stderr ---\n");
                }
                combined.push_str(&clean_stderr);
                if !combined.ends_with('\n') {
                    combined.push('\n');
                }
            }
            if !combined.is_empty()
                && let Ok(tmp) = tempfile::tempdir()
            {
                let local = tmp.path().join("output.log");
                if tokio::fs::write(&local, combined.as_bytes()).await.is_ok()
                    && let Some(guest) = self.provider.as_guest()
                {
                    let _ = guest.push_file(&spec.backend_ref, &local, &log_file).await;
                }
            }
        }

        Ok(ScriptRunOutcome {
            exit_code: exec_out.exit_code,
            stdout: clean_stdout,
            stderr: clean_stderr,
            truncated: false,
            result_file,
            bundle_dir: spec.want_bundle_dir.then_some(bundle_dir_path),
            out_dir: keep_out_dir,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper passing pre-computed guest paths"
    )]
    async fn stage_and_execute(
        &self,
        spec: &ScriptRunSpec,
        scrub: &Scrub,
        run_dir: &str,
        log_dir: &str,
        params_json_path: &str,
        env_path: &str,
        script_path: &str,
        artifact_guest_path: Option<&str>,
        result_file_path: &str,
        bundle_dir_path: &str,
        is_ps: bool,
    ) -> LabResult<lab_core::ExecOutput> {
        let host_tmp = tempfile::tempdir().map_err(internal)?;
        let params_local = host_tmp.path().join("params.json");
        let env_local = host_tmp
            .path()
            .join(if is_ps { "env.ps1" } else { "env.sh" });
        let script_local = host_tmp
            .path()
            .join(if is_ps { "script.ps1" } else { "script.sh" });

        let params_payload = serde_json::json!({
            "params": spec.params,
            "options": spec.options,
        });
        write_private_file(
            &params_local,
            serde_json::to_string_pretty(&params_payload)
                .map_err(internal)?
                .as_bytes(),
        )?;

        let env_content = if is_ps {
            render_env_ps1(
                &spec.params,
                &spec.options,
                params_json_path,
                artifact_guest_path,
                log_dir,
                result_file_path,
                bundle_dir_path,
            )
        } else {
            render_env_sh(
                &spec.params,
                &spec.options,
                params_json_path,
                artifact_guest_path,
                log_dir,
                result_file_path,
                bundle_dir_path,
            )
        };
        write_private_file(&env_local, env_content.as_bytes())?;
        write_private_file(&script_local, spec.script.as_bytes())?;

        // Push ephemeral files into the already-locked guest run directory.
        let guest = self.provider.require_guest().map_err(|e| scrub.err(e))?;
        guest
            .push_file(&spec.backend_ref, &params_local, params_json_path)
            .await
            .map_err(|e| scrub.err(e))?;
        guest
            .push_file(&spec.backend_ref, &env_local, env_path)
            .await
            .map_err(|e| scrub.err(e))?;
        guest
            .push_file(&spec.backend_ref, &script_local, script_path)
            .await
            .map_err(|e| scrub.err(e))?;

        if let (Some(art), Some(guest_art)) = (&spec.artifact, artifact_guest_path) {
            guest
                .push_file(&spec.backend_ref, &art.local_path, guest_art)
                .await
                .map_err(|e| scrub.err(e))?;
        }

        // Tighten file modes on Unix immediately after push (0600 for params/env, 0700 for script).
        if spec.os != OsFamily::Windows {
            let chmod_cmd = format!(
                "chmod 0600 {} {} && chmod 0700 {}",
                sh_quote(params_json_path),
                sh_quote(env_path),
                sh_quote(script_path),
            );
            let out = guest
                .exec(
                    &spec.backend_ref,
                    "/bin/sh",
                    &["-c".to_owned(), chmod_cmd],
                    Some(SETUP_TIMEOUT),
                )
                .await
                .map_err(|e| scrub.err(e))?;
            if out.exit_code != 0 {
                return Err(LabError::backend(
                    format!(
                        "failed to set 0600 permissions on guest run files: {}",
                        scrub.text(out.stderr.trim())
                    ),
                    None,
                ));
            }
        }

        let exec_fut = self.invoke_wrapped(spec, run_dir, env_path, script_path);
        if let Some(cancel) = &spec.cancellation {
            tokio::select! {
                () = cancel.cancelled() => {
                    Err(LabError::conflict("Operation was cancelled", None))
                }
                res = exec_fut => res,
            }
        } else {
            exec_fut.await
        }
    }

    async fn prepare_dirs(
        &self,
        backend_ref: &str,
        os: OsFamily,
        run_dir: &str,
        log_dir: &str,
        out_dir: Option<&str>,
        bundle_dir: Option<&str>,
    ) -> LabResult<()> {
        match os {
            OsFamily::Windows => {
                let mut dirs = vec![run_dir, log_dir];
                if let Some(od) = out_dir {
                    dirs.push(od);
                }
                if let Some(bd) = bundle_dir {
                    dirs.push(bd);
                }
                let mut ps_lines = vec![
                    "$ErrorActionPreference = 'Stop'".to_owned(),
                    "$ProgressPreference = 'SilentlyContinue'".to_owned(),
                ];
                for d in dirs {
                    let q = ps_quote(d);
                    ps_lines.push(format!(
                        "New-Item -ItemType Directory -Force -Path {q} | Out-Null"
                    ));
                    ps_lines.push(format!(
                        "& icacls.exe {q} /inheritance:r /grant:r 'SYSTEM:(OI)(CI)F' 'Administrators:(OI)(CI)F' | Out-Null"
                    ));
                }
                let out = exec_ps(
                    self.provider,
                    backend_ref,
                    &ps_lines.join("\n"),
                    SETUP_TIMEOUT,
                )
                .await?;
                if out.exit_code != 0 {
                    return Err(LabError::backend(
                        format!(
                            "failed to prepare locked Windows run directory (exit {}): {}",
                            out.exit_code,
                            out.stderr.trim()
                        ),
                        Some("Ensure the guest agent is running as SYSTEM or Administrator."),
                    ));
                }
            }
            OsFamily::Linux | OsFamily::MacOs => {
                let mut mkdir_args = vec![sh_quote(run_dir), sh_quote(log_dir)];
                if let Some(od) = out_dir {
                    mkdir_args.push(sh_quote(od));
                }
                if let Some(bd) = bundle_dir {
                    mkdir_args.push(sh_quote(bd));
                }
                let joined = mkdir_args.join(" ");
                let cmd = format!("umask 077 && mkdir -p {joined} && chmod 0700 {joined}");
                let out = self
                    .provider
                    .require_guest()?
                    .exec(
                        backend_ref,
                        "/bin/sh",
                        &["-c".to_owned(), cmd],
                        Some(SETUP_TIMEOUT),
                    )
                    .await?;
                if out.exit_code != 0 {
                    return Err(LabError::backend(
                        format!(
                            "failed to prepare locked guest run directory (exit {}): {}",
                            out.exit_code,
                            out.stderr.trim()
                        ),
                        None,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn invoke_wrapped(
        &self,
        spec: &ScriptRunSpec,
        run_dir: &str,
        env_path: &str,
        script_path: &str,
    ) -> LabResult<lab_core::ExecOutput> {
        match spec.shell {
            PackShell::Powershell => {
                let wrapper = format!(
                    "$RunDir = {}\n\
                     try {{\n\
                       . {}\n\
                       & {}\n\
                       $ec = if ($null -ne $LASTEXITCODE) {{ [int]$LASTEXITCODE }} else {{ 0 }}\n\
                     }} finally {{\n\
                       Remove-Item -LiteralPath $RunDir -Recurse -Force -ErrorAction SilentlyContinue\n\
                     }}\n\
                     exit $ec",
                    ps_quote(run_dir),
                    ps_quote(env_path),
                    ps_quote(script_path),
                );
                exec_ps(self.provider, &spec.backend_ref, &wrapper, spec.timeout).await
            }
            PackShell::Pwsh => {
                let wrapper = format!(
                    "$RunDir = {}\n\
                     try {{\n\
                       . {}\n\
                       & {}\n\
                       $ec = if ($null -ne $LASTEXITCODE) {{ [int]$LASTEXITCODE }} else {{ 0 }}\n\
                     }} finally {{\n\
                       Remove-Item -LiteralPath $RunDir -Recurse -Force -ErrorAction SilentlyContinue\n\
                     }}\n\
                     exit $ec",
                    ps_quote(run_dir),
                    ps_quote(env_path),
                    ps_quote(script_path),
                );
                let prog = if spec.os == OsFamily::Windows {
                    "pwsh.exe"
                } else {
                    "pwsh"
                };
                let args = vec![
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-EncodedCommand".to_owned(),
                    encode_utf16le_b64(&wrapper),
                ];
                self.provider
                    .require_guest()?
                    .exec(&spec.backend_ref, prog, &args, Some(spec.timeout))
                    .await
            }
            PackShell::Sh | PackShell::Bash => {
                let interp = match spec.shell {
                    PackShell::Bash => "/bin/bash",
                    _ => "/bin/sh",
                };
                let wrapper = format!(
                    "RUN_DIR={}\n\
                     trap 'rm -rf \"$RUN_DIR\"' EXIT INT TERM\n\
                     set -a\n\
                     . {}\n\
                     set +a\n\
                     {interp} {}",
                    sh_quote(run_dir),
                    sh_quote(env_path),
                    sh_quote(script_path),
                );
                self.provider
                    .require_guest()?
                    .exec(
                        &spec.backend_ref,
                        "/bin/sh",
                        &["-c".to_owned(), wrapper],
                        Some(spec.timeout),
                    )
                    .await
            }
        }
    }

    /// Best-effort removal of a guest directory (used for run dirs, output dirs, and log staging).
    pub async fn cleanup_dir(&self, backend_ref: &str, os: OsFamily, dir: &str) {
        let _ = match os {
            OsFamily::Windows => {
                let script = format!(
                    "Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue",
                    ps_quote(dir)
                );
                exec_ps(self.provider, backend_ref, &script, CLEANUP_TIMEOUT).await
            }
            OsFamily::Linux | OsFamily::MacOs => {
                let cmd = format!("rm -rf {}", sh_quote(dir));
                match self.provider.as_guest() {
                    Some(guest) => {
                        guest
                            .exec(
                                backend_ref,
                                "/bin/sh",
                                &["-c".to_owned(), cmd],
                                Some(CLEANUP_TIMEOUT),
                            )
                            .await
                    }
                    None => Ok(lab_core::ExecOutput {
                        exit_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }),
                }
            }
        };
    }

    async fn pull_text_optional(&self, backend_ref: &str, guest_path: &str) -> Option<String> {
        let tmp = tempfile::tempdir().ok()?;
        let local = tmp.path().join("result.json");
        let bytes = self
            .provider
            .as_guest()?
            .pull_file(backend_ref, guest_path, &local)
            .await
            .ok()?;
        if bytes == 0 || bytes > MAX_RESULT_FILE_BYTES {
            return None;
        }
        let raw = tokio::fs::read(&local).await.ok()?;
        let raw = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&raw);
        let text = String::from_utf8(raw.to_vec()).ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
}

/// Execute a PowerShell script via `-EncodedCommand` (UTF-16LE base64).
pub async fn exec_ps(
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    script: &str,
    timeout: Duration,
) -> LabResult<lab_core::ExecOutput> {
    let args = vec![
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-ExecutionPolicy".to_owned(),
        "Bypass".to_owned(),
        "-EncodedCommand".to_owned(),
        encode_utf16le_b64(script),
    ];
    provider
        .require_guest()?
        .exec(
            backend_ref,
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            &args,
            Some(timeout),
        )
        .await
}

fn encode_utf16le_b64(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// POSIX single-quote escaping (`'` -> `'\''`).
pub fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// PowerShell single-quote escaping (`'` -> `''`).
pub fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn render_env_sh(
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
    params_json: &str,
    artifact: Option<&str>,
    log_dir: &str,
    result_file: &str,
    bundle_dir: &str,
) -> String {
    let mut lines = vec![
        format!("export LAB_PARAMS_JSON={}", sh_quote(params_json)),
        format!("export LAB_LOG_DIR={}", sh_quote(log_dir)),
        format!("export LAB_RESULT_FILE={}", sh_quote(result_file)),
        format!("export LAB_BUNDLE_DIR={}", sh_quote(bundle_dir)),
    ];
    if let Some(art) = artifact {
        lines.push(format!("export LAB_ARTIFACT={}", sh_quote(art)));
    }
    for (k, v) in params {
        lines.push(format!(
            "export LAB_PARAM_{}={}",
            k.to_ascii_uppercase(),
            sh_quote(v)
        ));
    }
    for (k, v) in options {
        lines.push(format!(
            "export LAB_OPT_{}={}",
            k.to_ascii_uppercase(),
            sh_quote(v)
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn render_env_ps1(
    params: &BTreeMap<String, String>,
    options: &BTreeMap<String, String>,
    params_json: &str,
    artifact: Option<&str>,
    log_dir: &str,
    result_file: &str,
    bundle_dir: &str,
) -> String {
    let mut lines = vec![
        format!("$env:LAB_PARAMS_JSON = {}", ps_quote(params_json)),
        format!("$env:LAB_LOG_DIR = {}", ps_quote(log_dir)),
        format!("$env:LAB_RESULT_FILE = {}", ps_quote(result_file)),
        format!("$env:LAB_BUNDLE_DIR = {}", ps_quote(bundle_dir)),
    ];
    if let Some(art) = artifact {
        lines.push(format!("$env:LAB_ARTIFACT = {}", ps_quote(art)));
    }
    for (k, v) in params {
        lines.push(format!(
            "$env:LAB_PARAM_{} = {}",
            k.to_ascii_uppercase(),
            ps_quote(v)
        ));
    }
    for (k, v) in options {
        lines.push(format!(
            "$env:LAB_OPT_{} = {}",
            k.to_ascii_uppercase(),
            ps_quote(v)
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn write_private_file(path: &Path, bytes: &[u8]) -> LabResult<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(internal)?;
    f.write_all(bytes).map_err(internal)?;
    Ok(())
}
