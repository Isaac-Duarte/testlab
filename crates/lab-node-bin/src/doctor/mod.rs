//! Role-scoped worker node preflight checks (`lab-node doctor`).
//!
//! Uses [`lab_core::doctor`] (`Status`, `CheckResult`, `parse`, `report`) directly with zero
//! `labctl` dependency. Both Linux KVM and macOS Tart evaluators are pure functions compiled
//! on every platform so CI tests both check suites deterministically.

pub mod linux;
pub mod macos;

use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use lab_core::doctor::{CheckResult, Status, report};

/// Command probe outcome shared by Linux and macOS fact collectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    NotFound,
    TimedOut,
    SpawnError(String),
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

impl Cmd {
    /// Helper constructor for a successful command fixture in tests.
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self::Exited {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    /// Helper constructor for a failing command fixture in tests.
    pub fn err(code: i32, stderr: impl Into<String>) -> Self {
        Self::Exited {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    /// Return stdout when the command exited cleanly with code 0.
    pub fn success(&self) -> Option<&str> {
        match self {
            Self::Exited {
                code: Some(0),
                stdout,
                ..
            } => Some(stdout),
            _ => None,
        }
    }

    /// Combined stderr + stdout text for error classification.
    pub fn text(&self) -> String {
        match self {
            Self::Exited { stdout, stderr, .. } => format!("{stderr}\n{stdout}"),
            Self::SpawnError(e) => e.clone(),
            Self::NotFound => "command not found".into(),
            Self::TimedOut => "timed out".into(),
        }
    }

    /// First non-empty diagnostic line from stderr or stdout.
    pub fn first_error_line(&self) -> String {
        match self {
            Self::Exited { stdout, stderr, .. } => stderr
                .lines()
                .chain(stdout.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("unknown error")
                .to_owned(),
            Self::SpawnError(e) => e.clone(),
            Self::NotFound => "command not found".into(),
            Self::TimedOut => "command timed out".into(),
        }
    }
}

/// Run an external command with a hard timeout (5 seconds) without inheriting stdin.
pub async fn run_cmd(program: &str, args: &[&str]) -> Cmd {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Cmd::NotFound,
        Err(e) => return Cmd::SpawnError(e.to_string()),
    };

    match tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()).await {
        Ok(Ok(out)) => Cmd::Exited {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Ok(Err(e)) => Cmd::SpawnError(e.to_string()),
        Err(_) => Cmd::TimedOut,
    }
}

pub(crate) fn pass(id: &str, title: &str, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        id: id.into(),
        title: title.into(),
        status: Status::Pass,
        detail: detail.into(),
        fix: None,
    }
}

pub(crate) fn warn(
    id: &str,
    title: &str,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> CheckResult {
    CheckResult {
        id: id.into(),
        title: title.into(),
        status: Status::Warn,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

pub(crate) fn fail(
    id: &str,
    title: &str,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> CheckResult {
    CheckResult {
        id: id.into(),
        title: title.into(),
        status: Status::Fail,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

/// Format a byte count into human-friendly GiB/MiB text.
pub(crate) fn fmt_bytes(bytes: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    if bytes >= (1u64 << 30) {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.0} MiB", bytes as f64 / MIB)
    }
}

/// Probe disk `(total_bytes, free_bytes, existing_path)` for `path` via `rustix::fs::statvfs`.
pub(crate) fn probe_statvfs_bytes(path: &Path) -> Result<(u64, u64, std::path::PathBuf), String> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        match rustix::fs::statvfs(p) {
            Ok(st) => {
                let block_size = if st.f_frsize > 0 {
                    u128::from(st.f_frsize)
                } else {
                    u128::from(st.f_bsize)
                };
                let total = u128::from(st.f_blocks).saturating_mul(block_size);
                let free = u128::from(st.f_bavail).saturating_mul(block_size);
                return Ok((
                    u64::try_from(total).unwrap_or(u64::MAX),
                    u64::try_from(free).unwrap_or(u64::MAX),
                    p.to_path_buf(),
                ));
            }
            Err(rustix::io::Errno::NOENT) => {
                cur = p.parent();
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(format!("couldn't stat {}", path.display()))
}

/// Collect platform-appropriate worker node doctor checks.
pub async fn collect_checks(data_dir: &Path) -> Vec<CheckResult> {
    #[cfg(target_os = "macos")]
    {
        let facts = macos::probe(data_dir).await;
        macos::evaluate(&facts)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let facts = linux::probe(data_dir).await;
        linux::evaluate(&facts)
    }
}

/// Run `lab-node doctor`, write human or JSON output to `out`, and return the standard exit code
/// (`0` = pass, `1` = warnings, `2` = failures).
pub async fn run_doctor(
    data_dir: &Path,
    json: bool,
    color: bool,
    out: &mut dyn Write,
) -> anyhow::Result<i32> {
    let results = collect_checks(data_dir).await;
    render_results(&results, json, color, out)?;
    Ok(report::exit_code(&results))
}

/// Render doctor results as pretty JSON or plain/ANSI terminal text.
pub fn render_results(
    results: &[CheckResult],
    json: bool,
    color: bool,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    if json {
        let s = serde_json::to_string_pretty(results)?;
        writeln!(out, "{s}")?;
    } else {
        write!(out, "{}", report::render_text(results, color))?;
    }
    Ok(())
}
