//! Pure controller-host readiness evaluators: [`Facts`] → [`CheckResult`]s with no I/O.
//!
//! Under ADR-0007, `labd` is a pure controller; Linux KVM/libvirt and macOS Tart hypervisor checks
//! live in `lab-node doctor`. Checks here focus on controller readiness:
//! - [`network`]: Cloudflare Access JWKS and `cloudflared` tunnel readiness.
//! - [`mod@storage`]: data directory free space, filesystem type, and storage locations.
//! - [`host`]: Docker daemon (for `guacd`), controller RAM, `labd` health, and compute-node note.

pub mod host;
pub mod network;
pub mod storage;

use super::parse::Distro;
use super::{CheckResult, Facts, Status};

pub use host::{compute_nodes, docker, labd, memory, memory_status};
pub use network::cloudflare;
pub use storage::{disk_space, disk_status, filesystem, storage};

pub const GIB: u64 = 1 << 30;
/// Free space on the data dir below which doctor warns.
pub const DISK_WARN_BYTES: u64 = 100 * GIB;
/// Free space on the data dir below which doctor fails.
pub const DISK_FAIL_BYTES: u64 = 20 * GIB;
/// Free space on library/archive locations below which doctor warns.
pub const STORAGE_WARN_BYTES: u64 = 20 * GIB;
/// Total controller RAM below which doctor warns (2 GiB).
pub const RAM_WARN_TOTAL_KIB: u64 = 2 * 1024 * 1024;
/// Available controller RAM below which doctor warns (512 MiB).
pub const RAM_WARN_AVAILABLE_KIB: u64 = 512 * 1024;

/// Stable controller check ids, in report order.
pub const CHECK_IDS: &[&str] = &[
    "cloudflare",
    "docker",
    "disk-space",
    "filesystem",
    "storage-data",
    "storage-library",
    "storage-archive",
    "memory",
    "labd",
    "compute-nodes",
];

fn result(
    id: &str,
    title: &str,
    status: Status,
    detail: String,
    fix: Option<String>,
) -> CheckResult {
    CheckResult {
        id: id.into(),
        title: title.into(),
        status,
        detail,
        // Fixes only make sense when something is wrong.
        fix: if status == Status::Pass { None } else { fix },
    }
}

pub(super) fn pass(id: &str, title: &str, detail: impl Into<String>) -> CheckResult {
    result(id, title, Status::Pass, detail.into(), None)
}

pub(super) fn warn(
    id: &str,
    title: &str,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> CheckResult {
    result(id, title, Status::Warn, detail.into(), Some(fix.into()))
}

pub(super) fn fail(
    id: &str,
    title: &str,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> CheckResult {
    result(id, title, Status::Fail, detail.into(), Some(fix.into()))
}

/// Format a package-install command tailored to the detected Linux [`Distro`].
pub fn install(d: Distro, arch: &str, debian: &str, fedora: &str) -> String {
    match d {
        Distro::Arch => format!("sudo pacman -S --needed {arch}"),
        Distro::Debian => format!("sudo apt install {debian}"),
        Distro::Fedora => format!("sudo dnf install {fedora}"),
        Distro::Other => format!(
            "Install it with your package manager (Arch: {arch}; Debian/Ubuntu: {debian}; Fedora: {fedora})"
        ),
    }
}

pub(super) fn relogin(user: &str, group: &str) -> String {
    format!("sudo usermod -aG {group} {user}, then log out and back in")
}

/// Format a byte count for human display (e.g. `"155.7 GiB"`).
pub fn fmt_bytes(b: u64) -> String {
    let gib = b as f64 / GIB as f64;
    if gib >= 1024.0 {
        format!("{:.1} TiB", gib / 1024.0)
    } else if gib >= 1.0 {
        format!("{gib:.1} GiB")
    } else {
        format!("{:.0} MiB", b as f64 / (1u64 << 20) as f64)
    }
}

/// Evaluate all pure-controller doctor checks against `f` in [`CHECK_IDS`] order.
pub fn evaluate(f: &Facts) -> Vec<CheckResult> {
    let mut out = Vec::with_capacity(CHECK_IDS.len() + 1);
    if let Some(ref err) = f.config_error {
        out.push(warn(
            "config",
            "labd config",
            format!(
                "Couldn't read labd config ({err}); Cloudflare Access and custom storage paths couldn't be verified."
            ),
            "Run `sudo labctl doctor` or grant read access to labd.toml",
        ));
    }
    out.extend([cloudflare(f), docker(f), disk_space(f), filesystem(f)]);
    out.extend(storage(f));
    out.push(memory(f));
    out.push(labd(f));
    out.push(compute_nodes());
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::doctor::{Cmd, DiskFacts, LabdProbe};

    /// A healthy pure-controller host (zero local KVM/libvirt required). Tests break one thing at a time.
    pub(crate) fn healthy() -> Facts {
        Facts {
            distro: Distro::Arch,
            user: "alice".into(),
            docker_bin: Some("/usr/bin/docker".into()),
            docker_info: Cmd::ok("29.10.1|io.containerd.runc.v2,runc,\n"),
            cf_team_domain: Some("your-team.cloudflareaccess.com".into()),
            cf_jwks: Some(LabdProbe::Http {
                status: 200,
                body: crate::doctor::fixtures::CF_JWKS_OK.into(),
            }),
            cloudflared_bin: Some("/usr/bin/cloudflared".into()),
            cloudflared_service: Cmd::ok("active\n"),
            disk: Ok(DiskFacts {
                data_dir: "/srv/data".into(),
                exists: true,
                probed: "/srv/data".into(),
                free_bytes: 500 * GIB,
                total_bytes: 1000 * GIB,
            }),
            storage: vec![],
            mounts: Some("/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /srv xfs rw 0 0\n".into()),
            meminfo: Some("MemTotal: 8388608 kB\nMemAvailable: 6291456 kB\n".into()),
            labd_url: "http://127.0.0.1:7610".into(),
            labd: LabdProbe::Http {
                status: 200,
                body: r#"{"status":"ok","version":"0.1.0"}"#.into(),
            },
            config_error: None,
        }
    }

    pub(crate) fn get<'a>(rs: &'a [CheckResult], id: &str) -> &'a CheckResult {
        rs.iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no check {id}"))
    }

    pub(crate) fn one(f: &Facts, id: &str) -> CheckResult {
        get(&evaluate(f), id).clone()
    }

    fn exit_code_of(rs: &[CheckResult]) -> i32 {
        crate::doctor::exit_code(rs)
    }

    #[test]
    fn healthy_controller_all_pass_in_stable_order() {
        let rs = evaluate(&healthy());
        let ids: Vec<&str> = rs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, CHECK_IDS);
        assert_eq!(exit_code_of(&rs), 0);
        for r in &rs {
            assert_eq!(r.status, Status::Pass, "{r:?}");
            assert!(r.fix.is_none());
            assert_ne!(r.detail, "");
        }
        assert!(get(&rs, "filesystem").detail.starts_with("XFS on /srv"));
        assert!(
            get(&rs, "cloudflare")
                .detail
                .contains("your-team.cloudflareaccess.com")
        );
        assert!(get(&rs, "compute-nodes").detail.contains("lab-node doctor"));
    }

    #[test]
    fn pure_controller_without_procfs_or_kvm_does_not_fail() {
        // Pure-controller host (e.g. macOS or minimal container without /proc/meminfo or KVM).
        let mut f = healthy();
        f.meminfo = None;
        f.mounts = None;
        let rs = evaluate(&f);
        assert_eq!(exit_code_of(&rs), 0);
        assert_eq!(get(&rs, "memory").status, Status::Pass);
        assert_eq!(get(&rs, "compute-nodes").status, Status::Pass);
    }

    #[test]
    fn every_warn_or_fail_has_a_fix() {
        // A controller host where everything is broken.
        let mut f = healthy();
        f.distro = Distro::Debian;
        f.docker_bin = None;
        f.cf_team_domain = None;
        f.cf_jwks = None;
        f.cloudflared_bin = None;
        f.cloudflared_service = Cmd::NotFound;
        f.disk = Ok(DiskFacts {
            free_bytes: 5 * GIB,
            ..f.disk.clone().unwrap()
        });
        f.meminfo = Some("MemTotal: 1048576 kB\nMemAvailable: 262144 kB\n".into());
        f.labd = LabdProbe::Unreachable("connection refused".into());
        let rs = evaluate(&f);
        for r in &rs {
            if r.status != Status::Pass {
                assert!(r.fix.as_deref().is_some_and(|s| !s.is_empty()), "{r:?}");
            }
        }
        assert_eq!(exit_code_of(&rs), 2);
        assert!(
            get(&rs, "docker")
                .fix
                .as_deref()
                .unwrap()
                .contains("apt install docker.io")
        );
    }

    #[test]
    fn toml_get_reads_top_level_strings() {
        let t = "data_dir = \"/a\"\n# library_dir = \"/no\"\nlibrary_dir='/lib' # c\n[x]\narchive_dir = \"/no\"\n";
        assert_eq!(
            crate::doctor::probe::toml_get(t, "data_dir").as_deref(),
            Some("/a")
        );
        assert_eq!(
            crate::doctor::probe::toml_get(t, "library_dir").as_deref(),
            Some("/lib")
        );
        assert_eq!(crate::doctor::probe::toml_get(t, "archive_dir"), None);
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(fmt_bytes(155 * GIB + GIB / 2), "155.5 GiB");
        assert_eq!(fmt_bytes(2048 * GIB), "2.0 TiB");
        assert_eq!(fmt_bytes(512 << 20), "512 MiB");
    }

    #[test]
    fn unreadable_labd_config_reports_permission_warning_instead_of_false_cloudflare_warning() {
        let mut f = healthy();
        f.cf_team_domain = None;
        f.cf_jwks = None;
        f.config_error = Some("/etc/labd/labd.toml: Permission denied (os error 13)".into());
        let rs = evaluate(&f);
        let cfg = get(&rs, "config");
        assert_eq!(cfg.status, Status::Warn);
        assert!(cfg.detail.contains("Permission denied"), "{}", cfg.detail);

        let cf = get(&rs, "cloudflare");
        assert_eq!(cf.status, Status::Warn);
        assert!(
            cf.detail.contains("Skipped Cloudflare Access check"),
            "{}",
            cf.detail
        );
        assert!(!cf.detail.contains("isn't configured"), "{}", cf.detail);
    }
}
