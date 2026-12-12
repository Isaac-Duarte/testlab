//! `labctl doctor`: is this controller host ready to run Testlab (`labd`)?
//!
//! Under ADR-0007 `labd` is a pure controller with zero local hypervisor code; KVM/libvirt and
//! macOS Tart worker checks live in `lab-node doctor`. `labctl doctor` checks controller-host
//! readiness (config readability, Cloudflare Access & Tunnel, Docker for `guacd`, storage paths,
//! host memory, and `labd` health) so pure-controller hosts never fail for missing local KVM.
//!
//! Three layers, so everything but the IO is unit-testable:
//! - [`probe::gather`] does all the IO (files, external commands with timeouts, HTTP probes)
//!   concurrently and returns raw [`Facts`].
//! - [`checks::evaluate`] turns `Facts` into [`CheckResult`]s. Pure: no IO, no clock.
//! - [`parse`] holds the pure text parsers `checks` uses.
//!
//! The JSON form (`labctl doctor --json`) is a stable array of [`CheckResult`]; the web
//! first-run wizard shows the same results.

use std::path::PathBuf;

pub mod checks;
#[cfg(test)]
mod fixtures;
pub mod probe;

pub use checks::evaluate;
pub use lab_core::doctor::{CheckResult, Status, exit_code, parse, render_text, report, summary};

/// Result of running an external command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// The program isn't installed (not on PATH).
    NotFound,
    /// Killed after [`probe::CMD_TIMEOUT`].
    TimedOut,
    /// Couldn't be started for another reason.
    SpawnError(String),
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

impl Cmd {
    /// Convenience for tests and fixtures: exit 0 with this stdout.
    pub fn ok(stdout: &str) -> Self {
        Self::Exited {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    /// Convenience for tests and fixtures: exit `code` with this stderr.
    pub fn err(code: i32, stderr: &str) -> Self {
        Self::Exited {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    /// Stdout if the command ran and exited 0.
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

    /// stdout + stderr, for matching error messages wherever a tool chose to print them.
    pub fn text(&self) -> String {
        match self {
            Self::Exited { stdout, stderr, .. } => format!("{stdout}\n{stderr}"),
            Self::SpawnError(e) => e.clone(),
            Self::NotFound => "not installed".into(),
            Self::TimedOut => "timed out".into(),
        }
    }

    /// First non-empty line of stderr (or stdout), for "it failed with: ..." messages.
    pub fn first_error_line(&self) -> String {
        match self {
            Self::Exited { stdout, stderr, .. } => stderr
                .lines()
                .chain(stdout.lines())
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("no output")
                .to_owned(),
            other => other.text(),
        }
    }
}

/// Free space where Testlab keeps controller storage (`data_dir`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskFacts {
    /// The configured data dir.
    pub data_dir: PathBuf,
    pub exists: bool,
    /// What was measured: the data dir, or its nearest existing parent.
    pub probed: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// One storage location (see `/docs/admin/storage/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageFacts {
    /// "data", "library" or "archive".
    pub kind: &'static str,
    pub path: PathBuf,
    /// Not set in labd.toml: the default folder inside `data_dir`.
    pub default_location: bool,
    /// The drive mountpoint labd requires (`library_mount` / `archive_mount`).
    pub mount: Option<PathBuf>,
    /// Whether that mountpoint has a drive mounted (None: no mount required).
    pub mounted: Option<bool>,
    pub exists: bool,
    /// The user labd runs as, if found on this host.
    pub labd_user: Option<String>,
    /// Whether that user (else: you) can write the folder, or create it in its nearest
    /// existing parent. None: couldn't tell.
    pub writable: Option<bool>,
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    /// Block device (e.g. sda) the folder is on.
    pub device: Option<String>,
    pub rotational: Option<bool>,
    pub usb: Option<bool>,
}

/// Outcome of probing an HTTP endpoint (such as `GET <url>/api/health` or Cloudflare JWKS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabdProbe {
    Http { status: u16, body: String },
    Unreachable(String),
}

/// Everything doctor learned about the controller host, raw. Produced by [`probe::gather`],
/// consumed by [`checks::evaluate`]. Tests build this by hand from fixture strings.
#[derive(Debug, Clone)]
pub struct Facts {
    pub distro: parse::Distro,
    /// The login the checks are about (the invoking user when run with sudo).
    pub user: String,
    pub docker_bin: Option<PathBuf>,
    /// `docker info --format` [`parse::DOCKER_INFO_FORMAT`]
    pub docker_info: Cmd,
    /// Configured `auth.cloudflare_access.team_domain` from `labd.toml`, if any.
    pub cf_team_domain: Option<String>,
    /// Result of probing `https://<team_domain>/cdn-cgi/access/certs`, when configured.
    pub cf_jwks: Option<LabdProbe>,
    /// Path to `cloudflared` binary, if installed.
    pub cloudflared_bin: Option<PathBuf>,
    /// `systemctl is-active cloudflared-testlab` (or `cloudflared`).
    pub cloudflared_service: Cmd,
    pub disk: Result<DiskFacts, String>,
    /// Configured `data_dir`, `library_dir`, and `archive_dir` storage locations.
    pub storage: Vec<StorageFacts>,
    /// `/proc/mounts`
    pub mounts: Option<String>,
    /// `/proc/meminfo`
    pub meminfo: Option<String>,
    pub labd_url: String,
    pub labd: LabdProbe,
    /// Non-`NotFound` error reading `labd.toml` (e.g. `PermissionDenied` on `0640` config).
    pub config_error: Option<String>,
}

/// Run every controller readiness check against this host.
pub async fn run(opts: &probe::Options) -> Vec<CheckResult> {
    evaluate(&probe::gather(opts).await)
}
