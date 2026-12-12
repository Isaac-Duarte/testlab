//! Pure host readiness evaluators: [`Facts`] → [`CheckResult`]s with no I/O.
//!
//! Checks are organized by domain:
//! - [`virtualization`]: CPU extensions, KVM, libvirt, swtpm, UEFI/Secure Boot, and host tools.
//! - [`network`]: libvirt default NAT network, Docker `DOCKER-USER` forwarding, and Cloudflare Access/Tunnel.
//! - [`mod@storage`]: data directory free space, filesystem reflink support, and storage locations.
//! - [`host`]: Docker daemon, host RAM/KSM, and `labd` health.

pub mod host;
pub mod network;
pub mod storage;
pub mod virtualization;

use super::parse::Distro;
use super::{CheckResult, Facts, Status};

pub use host::{docker, labd, memory, memory_status};
pub use network::{cloudflare, docker_forward, libvirt_network};
pub use storage::{disk_space, disk_status, filesystem, hibernate_save, storage};
pub use virtualization::{
    cpu_virtualization, is_secure_boot_firmware, kvm, libvirt, libvirt_group, secure_boot_keys,
    swtpm, uefi_firmware,
};

pub const GIB: u64 = 1 << 30;
/// Free space on the data dir below which doctor warns.
pub const DISK_WARN_BYTES: u64 = 100 * GIB;
/// Free space on the data dir below which doctor fails.
pub const DISK_FAIL_BYTES: u64 = 20 * GIB;
/// Free space on library/archive locations below which doctor warns.
pub const STORAGE_WARN_BYTES: u64 = 20 * GIB;
/// Total RAM below which doctor warns.
pub const RAM_WARN_TOTAL_KIB: u64 = 32 * 1024 * 1024;
/// Available RAM below which doctor warns.
pub const RAM_WARN_AVAILABLE_KIB: u64 = 8 * 1024 * 1024;

/// Stable check ids, in report order.
pub const CHECK_IDS: &[&str] = &[
    "cpu-virtualization",
    "kvm",
    "libvirt",
    "libvirt-group",
    "libvirt-network",
    "swtpm",
    "uefi-firmware",
    "secure-boot-keys",
    "qemu-img",
    "xorriso",
    "docker-forward",
    "cloudflare",
    "docker",
    "disk-space",
    "filesystem",
    "storage-data",
    "storage-library",
    "storage-archive",
    "hibernate-save",
    "memory",
    "labd",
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

/// Evaluate all doctor checks against `f` in [`CHECK_IDS`] order.
pub fn evaluate(f: &Facts) -> Vec<CheckResult> {
    let libvirt = libvirt(f);
    let libvirt_ok = libvirt.status == Status::Pass;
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
    out.extend([
        cpu_virtualization(f),
        kvm(f),
        libvirt,
        libvirt_group(f, libvirt_ok),
        libvirt_network(f, libvirt_ok),
        swtpm(f),
        uefi_firmware(f),
        secure_boot_keys(f),
        virtualization::tool(
            f,
            "qemu-img",
            f.qemu_img.as_deref(),
            "create and convert VM disk images",
            ("qemu-img", "qemu-utils", "qemu-img"),
        ),
        virtualization::tool(
            f,
            "xorriso",
            f.xorriso.as_deref(),
            "build the small ISOs that carry unattended-install answers",
            ("xorriso", "xorriso", "xorriso"),
        ),
        docker_forward(f),
        cloudflare(f),
        docker(f),
        disk_space(f),
        filesystem(f),
    ]);
    out.extend(storage(f));
    out.push(hibernate_save(f));
    out.push(memory(f));
    out.push(labd(f));
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::doctor::{Cmd, DevAccess, DiskFacts, LabdProbe, SecureBootVars};

    /// A healthy host, built from fixture strings. Tests break one thing at a time.
    pub(crate) fn healthy() -> Facts {
        Facts {
            distro: Distro::Arch,
            user: "alice".into(),
            uid: 1000,
            via_sudo: false,
            process_gids: vec![956, 1000],
            user_primary_gid: Some(1000),
            etc_group: Some("root:x:0:\nlibvirt:x:956:alice\nkvm:x:992:\n".into()),
            cpuinfo: Some("vendor_id\t: GenuineIntel\nflags\t\t: fpu vmx sse\n".into()),
            kvm: DevAccess::Ok,
            virsh_version: Cmd::ok(
                "Using library: libvirt 12.10.0\nRunning hypervisor: QEMU 11.1.3\n",
            ),
            virsh_net_info: Cmd::ok("Name: default\nActive: yes\nAutostart: yes\nBridge: virbr0\n"),
            swtpm: Some("/usr/bin/swtpm".into()),
            swtpm_setup: Some("/usr/bin/swtpm_setup".into()),
            swtpm_ldd: Cmd::ok("\tlibcrypto.so.4 => /usr/lib/libcrypto.so.4 (0x1)\n"),
            firmware: vec!["/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd".into()],
            secure_boot_vars: SecureBootVars::Distro("/usr/share/OVMF/OVMF_VARS_4M.ms.fd".into()),
            qemu_img: Some("/usr/bin/qemu-img".into()),
            xorriso: Some("/usr/bin/xorriso".into()),
            docker_bin: Some("/usr/bin/docker".into()),
            docker_info: Cmd::ok("29.10.1|io.containerd.runc.v2,runc,\n"),
            iptables_docker_user: Cmd::ok(
                "-N DOCKER-USER\n-A DOCKER-USER -i virbr0 -j ACCEPT\n-A DOCKER-USER -o virbr0 -j ACCEPT\n",
            ),
            iptables_forward: Cmd::ok("-P FORWARD DROP\n"),
            libvirt_hook: Some("iptables -I DOCKER-USER $dir virbr0 -j ACCEPT".into()),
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
            hibernate_save: Some(DiskFacts {
                data_dir: "/var/lib/libvirt/qemu/save".into(),
                exists: true,
                probed: "/var/lib/libvirt/qemu/save".into(),
                free_bytes: 200 * GIB,
                total_bytes: 500 * GIB,
            }),
            storage: vec![],
            mounts: Some("/dev/sda1 / ext4 rw 0 0\n/dev/sdb1 /srv xfs rw 0 0\n".into()),
            meminfo: Some("MemTotal: 67108864 kB\nMemAvailable: 50331648 kB\n".into()),
            ksm_run: Some("1\n".into()),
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
    fn healthy_host_all_pass_in_stable_order() {
        let rs = evaluate(&healthy());
        let ids: Vec<&str> = rs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, CHECK_IDS);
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
    }

    #[test]
    fn every_warn_or_fail_has_a_fix() {
        // A host where nearly everything is wrong.
        let mut f = healthy();
        f.distro = Distro::Debian;
        f.cpuinfo = Some("vendor_id : AuthenticAMD\nflags : fpu\n".into());
        f.kvm = DevAccess::Missing;
        f.virsh_version = Cmd::NotFound;
        f.virsh_net_info = Cmd::NotFound;
        f.swtpm = None;
        f.firmware.clear();
        f.qemu_img = None;
        f.xorriso = None;
        f.iptables_docker_user = Cmd::err(1, "Permission denied (you must be root)");
        f.iptables_forward = Cmd::err(1, "Permission denied (you must be root)");
        f.libvirt_hook = None;
        f.docker_bin = None;
        f.cf_team_domain = None;
        f.cf_jwks = None;
        f.cloudflared_bin = None;
        f.cloudflared_service = Cmd::NotFound;
        f.disk = Ok(DiskFacts {
            free_bytes: 5 * GIB,
            ..f.disk.clone().unwrap()
        });
        f.meminfo = Some("MemTotal: 8000000 kB\nMemAvailable: 1000000 kB\n".into());
        f.labd = LabdProbe::Unreachable("connection refused".into());
        let rs = evaluate(&f);
        for r in &rs {
            if r.status != Status::Pass {
                assert!(r.fix.as_deref().is_some_and(|s| !s.is_empty()), "{r:?}");
            }
        }
        assert_eq!(exit_code_of(&rs), 2);
        assert!(
            get(&rs, "qemu-img")
                .fix
                .as_deref()
                .unwrap()
                .contains("apt install qemu-utils")
        );
        assert!(get(&rs, "kvm").fix.as_deref().unwrap().contains("kvm_amd"));
    }

    #[test]
    fn toml_get_reads_top_level_strings() {
        let t = "data_dir = \"/a\"\n# library_dir = \"/no\"\nlibrary_dir=\"/lib\" # c\n[x]\narchive_dir = \"/no\"\n";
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
