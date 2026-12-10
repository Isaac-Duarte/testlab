//! `labctl doctor`: is this host ready to run Testlab?
//!
//! Three layers, so everything but the IO is unit-testable:
//! - [`probe::gather`] does all the IO (files, external commands with timeouts, one HTTP
//!   request) concurrently and returns raw [`Facts`].
//! - [`checks::evaluate`] turns `Facts` into [`CheckResult`]s. Pure: no IO, no clock.
//! - [`parse`] holds the pure text parsers `checks` uses.
//!
//! The JSON form (`labctl doctor --json`) is a stable array of [`CheckResult`]; the web
//! first-run wizard shows the same results.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub mod checks;
#[cfg(test)]
mod fixtures;
pub mod parse;
pub mod probe;
pub mod report;

pub use checks::evaluate;
pub use report::{exit_code, render_text, summary};

/// Outcome of one check. Ordered by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

/// One line of the doctor report. This is the stable `--json` schema:
/// `{ "id": "kvm", "title": "KVM device", "status": "pass"|"warn"|"fail", "detail": "...", "fix": "..."|null }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Stable machine-readable id (never renamed; the web wizard keys on it).
    pub id: String,
    /// Short human title.
    pub title: String,
    pub status: Status,
    /// One plain-English sentence or two: what we found and why it matters.
    pub detail: String,
    /// For warn/fail: the exact command or step that fixes it. Always `None` on pass.
    pub fix: Option<String>,
}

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

/// Can the current user open `/dev/kvm` read-write?
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevAccess {
    Ok,
    Missing,
    Denied,
    Other(String),
}

/// Free space where Testlab keeps its disks.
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

/// One storage location (see `docs/storage.md`).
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

/// Outcome of probing `GET <url>/api/health` on `labd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabdProbe {
    Http { status: u16, body: String },
    Unreachable(String),
}

/// The Secure Boot NVRAM template new Windows machines start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecureBootVars {
    /// A firmware descriptor lists a template with Microsoft's keys enrolled.
    Distro(PathBuf),
    /// Only an empty template (setup mode): labd enrolls Microsoft's keys into a copy in
    /// `<data_dir>/firmware` when it starts; `made` is that copy if it exists already.
    Testlab {
        template: PathBuf,
        made: Option<PathBuf>,
    },
    /// No Secure Boot firmware descriptor.
    Missing,
}

/// Everything doctor learned about the host, raw. Produced by [`probe::gather`], consumed by
/// [`checks::evaluate`]. Tests build this by hand from fixture strings.
#[derive(Debug, Clone)]
pub struct Facts {
    pub distro: parse::Distro,
    /// The login the checks are about (the invoking user when run with sudo).
    pub user: String,
    /// Real uid of this process.
    pub uid: u32,
    /// Run as root via sudo (so `user` is `$SUDO_USER`, and session groups are root's).
    pub via_sudo: bool,
    /// Supplementary groups of this process (from `/proc/self/status`).
    pub process_gids: Vec<u32>,
    /// `user`'s primary group from `/etc/passwd`.
    pub user_primary_gid: Option<u32>,
    pub etc_group: Option<String>,
    pub cpuinfo: Option<String>,
    pub kvm: DevAccess,
    /// `virsh -c qemu:///system version`
    pub virsh_version: Cmd,
    /// `virsh -c qemu:///system net-info default`
    pub virsh_net_info: Cmd,
    pub swtpm: Option<PathBuf>,
    pub swtpm_setup: Option<PathBuf>,
    /// `ldd <swtpm>`
    pub swtpm_ldd: Cmd,
    /// Candidate OVMF firmware files that exist, in preference order.
    pub firmware: Vec<PathBuf>,
    /// Where new Windows machines' Secure Boot keys come from.
    pub secure_boot_vars: SecureBootVars,
    pub qemu_img: Option<PathBuf>,
    pub xorriso: Option<PathBuf>,
    pub docker_bin: Option<PathBuf>,
    /// `docker info --format` [`parse::DOCKER_INFO_FORMAT`]
    pub docker_info: Cmd,
    /// `iptables -S DOCKER-USER`
    pub iptables_docker_user: Cmd,
    /// `iptables -S FORWARD`
    pub iptables_forward: Cmd,
    /// Contents of `/etc/libvirt/hooks/network`, if present.
    pub libvirt_hook: Option<String>,
    /// Configured `auth.cloudflare_access.team_domain` from `labd.toml`, if any.
    pub cf_team_domain: Option<String>,
    /// Result of probing `https://<team_domain>/cdn-cgi/access/certs`, when configured.
    pub cf_jwks: Option<LabdProbe>,
    /// Path to `cloudflared` binary, if installed.
    pub cloudflared_bin: Option<PathBuf>,
    /// `systemctl is-active cloudflared-testlab` (or `cloudflared`).
    pub cloudflared_service: Cmd,
    pub disk: Result<DiskFacts, String>,
    /// Free space where libvirt saves hibernated VM memory (`/var/lib/libvirt/qemu/save`),
    /// or `None` if inaccessible.
    pub hibernate_save: Option<DiskFacts>,
    /// Configured `data_dir`, `library_dir`, and `archive_dir` storage locations.
    pub storage: Vec<StorageFacts>,
    /// `/proc/mounts`
    pub mounts: Option<String>,
    /// `/proc/meminfo`
    pub meminfo: Option<String>,
    /// `/sys/kernel/mm/ksm/run`
    pub ksm_run: Option<String>,
    pub labd_url: String,
    pub labd: LabdProbe,
}

/// Run every check against this host.
pub async fn run(opts: &probe::Options) -> Vec<CheckResult> {
    evaluate(&probe::gather(opts).await)
}
