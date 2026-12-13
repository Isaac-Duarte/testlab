//! Linux KVM/libvirt worker preflight checks (`/dev/kvm`, libvirt, `qemu-img`, `xorriso`,
//! `swtpm`, OVMF, `virbr0`, `DOCKER-USER`, disk space, hibernate save-space, memory).

use std::path::{Path, PathBuf};

use lab_core::doctor::parse::{self, CpuVendor, Distro};
use lab_core::doctor::{CheckResult, SecureBootVars};

use super::{Cmd, fail, fmt_bytes, pass, probe_statvfs_bytes, run_cmd, warn};

const DISK_FAIL_BYTES: u64 = 20 << 30;
const DISK_WARN_BYTES: u64 = 100 << 30;
const SAVE_WARN_BYTES: u64 = 16 << 30;
const RAM_WARN_TOTAL_KIB: u64 = 16 << 20;
const RAM_WARN_AVAIL_KIB: u64 = 4 << 20;
const LIBVIRT_URI: &str = "qemu:///system?no_tty=1";
const POLKIT_UNAUTHORIZED_MSG: &str =
    "authentication required: not authorized for qemu:///system (polkit)";

/// Whether the outcome of a non-interactive `pkcheck` allows invoking `virsh`.
fn pkcheck_allows_virsh(res: &Cmd) -> bool {
    matches!(res, Cmd::NotFound | Cmd::Exited { code: Some(0), .. })
}

/// Non-interactive Polkit check for `org.libvirt.unix.manage` so probing `qemu:///system`
/// never triggers an interactive desktop password prompt.
async fn libvirt_authorized_without_prompt() -> bool {
    if rustix::process::geteuid().is_root() {
        return true;
    }
    let pid = std::process::id().to_string();
    // Explicitly omit `-u` / `--allow-user-interaction` so Polkit never spawns a prompt.
    let res = run_cmd(
        "pkcheck",
        &["--action-id", "org.libvirt.unix.manage", "--process", &pid],
    )
    .await;
    pkcheck_allows_virsh(&res)
}

/// Access status for `/dev/kvm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevAccess {
    Ok,
    Missing,
    Denied,
    Other(String),
}

/// Disk free-space probe snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSnapshot {
    pub path: PathBuf,
    pub probed: PathBuf,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

/// Pure host facts collected for Linux KVM node checks.
#[derive(Debug, Clone)]
pub struct LinuxFacts {
    pub user: String,
    pub distro: Distro,
    pub cpuinfo: Option<String>,
    pub meminfo: Option<String>,
    pub kvm: DevAccess,
    pub virsh_version: Cmd,
    pub qemu_img: Option<PathBuf>,
    pub xorriso: Option<PathBuf>,
    pub swtpm: Option<PathBuf>,
    pub swtpm_ldd: Cmd,
    pub ovmf: SecureBootVars,
    pub virsh_net_info: Cmd,
    pub docker_bin: Option<PathBuf>,
    pub iptables_docker_user: Cmd,
    pub iptables_forward: Cmd,
    pub libvirt_hook: Option<String>,
    pub disk: Result<DiskSnapshot, String>,
    pub save_space: Option<DiskSnapshot>,
    pub updater_path_active: Cmd,
}

/// Collect live Linux host facts asynchronously.
pub async fn probe(data_dir: &Path) -> LinuxFacts {
    let user = std::env::var("USER").unwrap_or_else(|_| "lab-node".into());
    let distro =
        std::fs::read_to_string("/etc/os-release").map_or(Distro::Other, |s| parse::distro(&s));
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok();
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();

    let kvm = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => DevAccess::Ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DevAccess::Missing,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => DevAccess::Denied,
        Err(e) => DevAccess::Other(e.to_string()),
    };

    let virsh = which::which("virsh").ok();
    let qemu_img = which::which("qemu-img").ok();
    let xorriso = which::which("xorriso").ok();
    let swtpm = which::which("swtpm").ok();
    let docker_bin = which::which("docker").ok();

    let (
        (virsh_version, virsh_net_info),
        swtpm_ldd,
        iptables_docker_user,
        iptables_forward,
        updater_path_active,
    ) = tokio::join!(
        async {
            if virsh.is_none() {
                return (Cmd::NotFound, Cmd::NotFound);
            }
            if !libvirt_authorized_without_prompt().await {
                return (
                    Cmd::err(1, POLKIT_UNAUTHORIZED_MSG),
                    Cmd::err(1, POLKIT_UNAUTHORIZED_MSG),
                );
            }
            tokio::join!(
                run_cmd("virsh", &["-c", LIBVIRT_URI, "version"]),
                run_cmd("virsh", &["-c", LIBVIRT_URI, "net-info", "default"]),
            )
        },
        async {
            match &swtpm {
                Some(p) => run_cmd("ldd", &[&p.to_string_lossy()]).await,
                None => Cmd::NotFound,
            }
        },
        async {
            if docker_bin.is_some() {
                run_cmd("iptables", &["-S", "DOCKER-USER"]).await
            } else {
                Cmd::NotFound
            }
        },
        async {
            if docker_bin.is_some() {
                run_cmd("iptables", &["-S", "FORWARD"]).await
            } else {
                Cmd::NotFound
            }
        },
        run_cmd(
            "systemctl",
            &["--no-ask-password", "is-active", "lab-node-updater.path"],
        ),
    );

    let ovmf = probe_ovmf(data_dir);
    let libvirt_hook = std::fs::read_to_string("/etc/libvirt/hooks/network").ok();

    let disk =
        probe_statvfs_bytes(data_dir).map(|(total_bytes, free_bytes, probed)| DiskSnapshot {
            path: data_dir.to_path_buf(),
            probed,
            total_bytes,
            free_bytes,
        });
    let save_path = Path::new("/var/lib/libvirt/qemu/save");
    let save_space =
        probe_statvfs_bytes(save_path)
            .ok()
            .map(|(total_bytes, free_bytes, probed)| DiskSnapshot {
                path: save_path.to_path_buf(),
                probed,
                total_bytes,
                free_bytes,
            });

    LinuxFacts {
        user,
        distro,
        cpuinfo,
        meminfo,
        kvm,
        virsh_version,
        qemu_img,
        xorriso,
        swtpm,
        swtpm_ldd,
        ovmf,
        virsh_net_info,
        docker_bin,
        iptables_docker_user,
        iptables_forward,
        libvirt_hook,
        disk,
        save_space,
        updater_path_active,
    }
}

fn probe_ovmf(data_dir: &Path) -> SecureBootVars {
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/usr/share/qemu/firmware")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    let docs: Vec<String> = paths
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let refs: Vec<&str> = docs.iter().map(String::as_str).collect();
    let made = [data_dir.join("firmware/OVMF_VARS.testlab-ms.fd")]
        .into_iter()
        .find(|p| p.exists());
    parse::secure_boot_vars(refs, Path::exists, made)
}

fn pkg_install(distro: Distro, arch: &str, deb: &str, fed: &str) -> String {
    match distro {
        Distro::Arch => format!("sudo pacman -S --needed {arch}"),
        Distro::Debian => format!("sudo apt-get install -y {deb}"),
        Distro::Fedora => format!("sudo dnf install -y {fed}"),
        Distro::Other => format!("Install packages: {deb} (or {fed})"),
    }
}

/// Evaluate all Linux KVM worker checks purely from `facts`.
pub fn evaluate(f: &LinuxFacts) -> Vec<CheckResult> {
    let lv = check_libvirt(f);
    let lv_ok = lv.status == lab_core::doctor::Status::Pass;
    vec![
        check_cpu_virt(f),
        check_kvm(f),
        lv,
        check_qemu_img(f),
        check_xorriso(f),
        check_swtpm(f),
        check_ovmf(f),
        check_virbr0(f, lv_ok),
        check_docker_user(f),
        check_disk_space(f),
        check_save_space(f),
        check_memory(f),
        check_remote_update(f),
    ]
}

fn check_cpu_virt(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "cpu-virtualization";
    const T: &str = "CPU virtualization";
    let Some(text) = f.cpuinfo.as_deref() else {
        return fail(
            ID,
            T,
            "Couldn't read /proc/cpuinfo.",
            "Run `lab-node doctor` directly on the Linux KVM host.",
        );
    };
    if let Some(flag) = parse::cpu_virt_flag(text) {
        pass(ID, T, format!("{} is available.", flag.describe()))
    } else {
        let ext = match parse::cpu_vendor(text) {
            CpuVendor::Amd => "SVM Mode (AMD-V)",
            CpuVendor::Intel => "Intel VT-x",
            CpuVendor::Other => "VT-x / AMD-V",
        };
        fail(
            ID,
            T,
            "No vmx/svm virtualization flag found in /proc/cpuinfo.",
            format!("Enable {ext} in BIOS/UEFI (or nested virtualization if running inside a VM)."),
        )
    }
}

fn check_kvm(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "kvm";
    const T: &str = "KVM device";
    let module = match f.cpuinfo.as_deref().map(parse::cpu_vendor) {
        Some(CpuVendor::Amd) => "kvm_amd",
        _ => "kvm_intel",
    };
    match &f.kvm {
        DevAccess::Ok => pass(ID, T, format!("/dev/kvm is accessible by {}.", f.user)),
        DevAccess::Missing => fail(
            ID,
            T,
            "/dev/kvm does not exist (KVM kernel module not loaded).",
            format!("sudo modprobe {module}"),
        ),
        DevAccess::Denied => fail(
            ID,
            T,
            format!("{} cannot open /dev/kvm (permission denied).", f.user),
            format!("sudo usermod -aG kvm {} && newgrp kvm", f.user),
        ),
        DevAccess::Other(e) => fail(
            ID,
            T,
            format!("Couldn't open /dev/kvm: {e}."),
            format!("sudo modprobe {module}"),
        ),
    }
}

fn check_libvirt(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "libvirt";
    const T: &str = "libvirt";
    let start = "sudo systemctl enable --now libvirtd.service";
    match &f.virsh_version {
        Cmd::NotFound => fail(
            ID,
            T,
            "virsh is not installed (libvirt missing).",
            format!(
                "{} && {start}",
                pkg_install(
                    f.distro,
                    "libvirt qemu-base dnsmasq",
                    "libvirt-daemon-system qemu-system-x86 libvirt-clients",
                    "libvirt qemu-kvm"
                )
            ),
        ),
        Cmd::TimedOut => fail(
            ID,
            T,
            "virsh timed out talking to qemu:///system.",
            "sudo systemctl restart libvirtd.service",
        ),
        Cmd::SpawnError(e) => fail(ID, T, format!("Couldn't run virsh: {e}."), start),
        c @ Cmd::Exited { .. } => {
            if let Some(out) = c.success() {
                let (lib, hyp) = parse::virsh_version(out);
                let lib = lib.map(|v| format!(" {v}")).unwrap_or_default();
                let hyp = hyp.map(|h| format!(" ({h})")).unwrap_or_default();
                return pass(
                    ID,
                    T,
                    format!("libvirt{lib} reachable at qemu:///system{hyp}."),
                );
            }
            let text = c.text().to_ascii_lowercase();
            if text.contains("permission denied")
                || text.contains("authentication")
                || text.contains("polkit")
                || text.contains("access denied")
            {
                fail(
                    ID,
                    T,
                    format!("{} is not authorized for qemu:///system.", f.user),
                    format!("sudo usermod -aG libvirt {} && newgrp libvirt", f.user),
                )
            } else {
                fail(
                    ID,
                    T,
                    format!("Cannot reach qemu:///system: {}", c.first_error_line()),
                    start,
                )
            }
        }
    }
}

fn check_qemu_img(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "qemu-img";
    const T: &str = "qemu-img";
    match &f.qemu_img {
        Some(p) => pass(ID, T, format!("qemu-img found at {}.", p.display())),
        None => fail(
            ID,
            T,
            "qemu-img is missing (required for qcow2 linked clones and snapshots).",
            pkg_install(f.distro, "qemu-img", "qemu-utils", "qemu-img"),
        ),
    }
}

fn check_xorriso(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "xorriso";
    const T: &str = "xorriso";
    match &f.xorriso {
        Some(p) => pass(ID, T, format!("xorriso found at {}.", p.display())),
        None => fail(
            ID,
            T,
            "xorriso is missing (required to build unattended-install and cloud-init seed ISOs).",
            pkg_install(f.distro, "xorriso", "xorriso", "xorriso"),
        ),
    }
}

fn check_swtpm(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "swtpm";
    const T: &str = "swtpm (virtual TPM)";
    let pkgs = pkg_install(f.distro, "swtpm", "swtpm swtpm-tools", "swtpm swtpm-tools");
    let Some(path) = f.swtpm.as_deref() else {
        return fail(
            ID,
            T,
            "swtpm is not installed (required for Windows 11 virtual TPM 2.0).",
            pkgs,
        );
    };
    match &f.swtpm_ldd {
        Cmd::Exited {
            code,
            stdout,
            stderr,
        } => {
            let mut missing = parse::ldd_missing(stdout);
            missing.extend(parse::ldd_missing(stderr));
            if !missing.is_empty() {
                return fail(
                    ID,
                    T,
                    format!(
                        "swtpm ({}) is missing shared libraries: {}.",
                        path.display(),
                        missing.join(", ")
                    ),
                    format!("Reinstall swtpm: {pkgs}"),
                );
            }
            if *code != Some(0) {
                return warn(
                    ID,
                    T,
                    format!(
                        "swtpm found at {}, but `ldd` exited with {:?}.",
                        path.display(),
                        code
                    ),
                    format!("Verify `ldd {}` succeeds on the host.", path.display()),
                );
            }
        }
        Cmd::TimedOut | Cmd::SpawnError(_) => {
            return warn(
                ID,
                T,
                format!(
                    "swtpm found at {}, but `ldd` could not verify its shared libraries.",
                    path.display()
                ),
                format!(
                    "Run `ldd {}` manually to verify dependencies.",
                    path.display()
                ),
            );
        }
        Cmd::NotFound => {}
    }
    pass(ID, T, format!("swtpm ready at {}.", path.display()))
}

fn check_ovmf(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "ovmf";
    const T: &str = "OVMF / Secure Boot";
    match &f.ovmf {
        SecureBootVars::Distro(p) => pass(
            ID,
            T,
            format!(
                "UEFI Secure Boot firmware with enrolled keys at {}.",
                p.display()
            ),
        ),
        SecureBootVars::Testlab { template, made } => match made {
            Some(m) => pass(
                ID,
                T,
                format!(
                    "OVMF template {} ready with Testlab-enrolled keys at {}.",
                    template.display(),
                    m.display()
                ),
            ),
            None => pass(
                ID,
                T,
                format!(
                    "OVMF Secure Boot template found at {} (keys will be enrolled on first use).",
                    template.display()
                ),
            ),
        },
        SecureBootVars::Missing => fail(
            ID,
            T,
            "No x86_64 UEFI Secure Boot firmware descriptors found under /usr/share/qemu/firmware.",
            pkg_install(f.distro, "edk2-ovmf", "ovmf", "edk2-ovmf"),
        ),
    }
}

fn check_virbr0(f: &LinuxFacts, libvirt_ok: bool) -> CheckResult {
    const ID: &str = "libvirt-network";
    const T: &str = "Default VM network (virbr0)";
    if let Some(out) = f.virsh_net_info.success() {
        return match parse::virsh_net_info(out) {
            Some(n) if n.active && n.autostart => pass(
                ID,
                T,
                format!(
                    "Libvirt 'default' NAT network active and autostart enabled (bridge {}).",
                    n.bridge.as_deref().unwrap_or("virbr0")
                ),
            ),
            Some(n) if !n.active => fail(
                ID,
                T,
                "Libvirt 'default' network is not active.",
                "sudo virsh -c qemu:///system net-start default && sudo virsh -c qemu:///system net-autostart default",
            ),
            Some(_) => warn(
                ID,
                T,
                "Libvirt 'default' network is active but autostart is disabled.",
                "sudo virsh -c qemu:///system net-autostart default",
            ),
            None => warn(
                ID,
                T,
                "Couldn't parse `virsh net-info default` output.",
                "sudo virsh -c qemu:///system net-info default",
            ),
        };
    }
    if !libvirt_ok {
        return warn(
            ID,
            T,
            "Skipped because libvirt is not reachable.",
            "Fix the libvirt check above and re-run `lab-node doctor`.",
        );
    }
    fail(
        ID,
        T,
        format!(
            "Libvirt 'default' network check failed: {}",
            f.virsh_net_info.first_error_line()
        ),
        "sudo virsh -c qemu:///system net-start default && sudo virsh -c qemu:///system net-autostart default",
    )
}

fn check_docker_user(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "docker-user";
    const T: &str = "Docker DOCKER-USER chain";
    if f.docker_bin.is_none() {
        return pass(
            ID,
            T,
            "Docker is not installed; virbr0 traffic is unobstructed.",
        );
    }
    let add_rules = "sudo iptables -I DOCKER-USER -i virbr0 -j ACCEPT && sudo iptables -I DOCKER-USER -o virbr0 -j ACCEPT";
    let hook_ok = f
        .libvirt_hook
        .as_deref()
        .is_some_and(|h| h.contains("DOCKER-USER") && h.contains("virbr"));
    let rules = f.iptables_docker_user.success();
    let rules_ok = rules.is_some_and(|r| parse::iptables_allows_iface(r, "virbr0"));
    let policy = f
        .iptables_forward
        .success()
        .and_then(|r| parse::iptables_policy(r, "FORWARD"));
    let unreadable = parse::needs_root(&f.iptables_docker_user.text())
        || matches!(f.iptables_docker_user, Cmd::NotFound);

    if rules_ok {
        return pass(ID, T, "DOCKER-USER allows VM traffic on virbr0.");
    }
    if policy.as_deref() == Some("ACCEPT") {
        return pass(
            ID,
            T,
            "FORWARD policy is ACCEPT; Docker is not blocking virbr0.",
        );
    }
    if hook_ok && rules.is_none() {
        return pass(
            ID,
            T,
            "Libvirt network hook configures DOCKER-USER for virbr0 (run as root to inspect live rules).",
        );
    }
    if unreadable {
        return warn(
            ID,
            T,
            "Docker is installed; checking DOCKER-USER rules requires root privileges.",
            "Run `sudo lab-node doctor` or install testlab-docker-user.service via `sudo lab-node service install`",
        );
    }
    fail(
        ID,
        T,
        "Docker's FORWARD policy drops VM traffic on virbr0.",
        format!("{add_rules} (or run `sudo lab-node service install`)"),
    )
}

fn check_disk_space(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "disk-space";
    const T: &str = "Node disk space";
    let d = match &f.disk {
        Ok(d) => d,
        Err(e) => {
            return fail(
                ID,
                T,
                format!("Couldn't check node data_dir free space: {e}."),
                "Verify data_dir is mounted and readable.",
            );
        }
    };
    let detail = format!(
        "{} free of {} at {}.",
        fmt_bytes(d.free_bytes),
        fmt_bytes(d.total_bytes),
        d.path.display()
    );
    if d.free_bytes < DISK_FAIL_BYTES {
        fail(
            ID,
            T,
            format!("{detail} Under 20 GiB free."),
            "Free disk space or point data_dir to a larger volume.",
        )
    } else if d.free_bytes < DISK_WARN_BYTES {
        warn(
            ID,
            T,
            format!("{detail} Under 100 GiB free."),
            "Consider a larger volume if running multiple Windows VMs.",
        )
    } else {
        pass(ID, T, detail)
    }
}

fn check_save_space(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "save-space";
    const T: &str = "Hibernation save space";
    let Some(d) = &f.save_space else {
        return pass(
            ID,
            T,
            "Couldn't stat /var/lib/libvirt/qemu/save (informational; run as root or libvirt member).",
        );
    };
    let detail = format!(
        "{} free of {} in {}.",
        fmt_bytes(d.free_bytes),
        fmt_bytes(d.total_bytes),
        d.path.display()
    );
    if d.free_bytes < SAVE_WARN_BYTES {
        warn(
            ID,
            T,
            format!("{detail} Hibernating large VMs may run low on disk space."),
            "Free space on the filesystem backing /var/lib/libvirt/qemu/save.",
        )
    } else {
        pass(ID, T, detail)
    }
}

fn check_memory(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "memory";
    const T: &str = "Host memory";
    let Some(m) = f.meminfo.as_deref().and_then(parse::meminfo) else {
        return warn(
            ID,
            T,
            "Couldn't read /proc/meminfo.",
            "Run `lab-node doctor` directly on the Linux host.",
        );
    };
    let detail = format!(
        "{} total, {} available.",
        fmt_bytes(m.total_kib.saturating_mul(1024)),
        fmt_bytes(m.available_kib.saturating_mul(1024))
    );
    if m.total_kib < RAM_WARN_TOTAL_KIB || m.available_kib < RAM_WARN_AVAIL_KIB {
        warn(
            ID,
            T,
            format!("{detail} Low RAM limits concurrent Windows VMs."),
            "Free memory or add RAM for more concurrent VMs.",
        )
    } else {
        pass(ID, T, detail)
    }
}

fn check_remote_update(f: &LinuxFacts) -> CheckResult {
    const ID: &str = "remote-update";
    const T: &str = "Remote node updates";
    if f.updater_path_active
        .success()
        .is_some_and(|s| s.trim() == "active")
    {
        pass(
            ID,
            T,
            "lab-node-updater.path is active; remote binary updates are enabled.",
        )
    } else {
        warn(
            ID,
            T,
            "lab-node-updater.path is not active; remote updates from the controller are unavailable (manual `lab-node upgrade` still works).",
            "sudo lab-node service install",
        )
    }
}

#[cfg(test)]
mod tests {
    use lab_core::doctor::Status;

    use super::*;

    fn healthy_facts() -> LinuxFacts {
        LinuxFacts {
            user: "lab-node".into(),
            distro: Distro::Debian,
            cpuinfo: Some("vendor_id : GenuineIntel\nflags : fpu vmx\n".into()),
            meminfo: Some("MemTotal: 67108864 kB\nMemAvailable: 41943040 kB\n".into()),
            kvm: DevAccess::Ok,
            virsh_version: Cmd::ok(
                "Using library: libvirt 10.0.0\nRunning hypervisor: QEMU 8.2.0\n",
            ),
            qemu_img: Some(PathBuf::from("/usr/bin/qemu-img")),
            xorriso: Some(PathBuf::from("/usr/bin/xorriso")),
            swtpm: Some(PathBuf::from("/usr/bin/swtpm")),
            swtpm_ldd: Cmd::ok("\tlibtpms.so.0 => /usr/lib/libtpms.so.0\n"),
            ovmf: SecureBootVars::Distro(PathBuf::from("/usr/share/OVMF/OVMF_VARS_4M.ms.fd")),
            virsh_net_info: Cmd::ok("Active: yes\nAutostart: yes\nBridge: virbr0\n"),
            docker_bin: Some(PathBuf::from("/usr/bin/docker")),
            iptables_docker_user: Cmd::ok(
                "-A DOCKER-USER -i virbr+ -j ACCEPT\n-A DOCKER-USER -o virbr+ -j ACCEPT\n",
            ),
            iptables_forward: Cmd::ok("-P FORWARD DROP\n"),
            libvirt_hook: None,
            disk: Ok(DiskSnapshot {
                path: PathBuf::from("/var/lib/lab-node"),
                probed: PathBuf::from("/var/lib/lab-node"),
                total_bytes: 500 << 30,
                free_bytes: 300 << 30,
            }),
            save_space: Some(DiskSnapshot {
                path: PathBuf::from("/var/lib/libvirt/qemu/save"),
                probed: PathBuf::from("/var/lib/libvirt/qemu/save"),
                total_bytes: 500 << 30,
                free_bytes: 200 << 30,
            }),
            updater_path_active: Cmd::ok("active\n"),
        }
    }

    #[test]
    fn healthy_kvm_host_passes_all_checks() {
        let results = evaluate(&healthy_facts());
        assert_eq!(
            lab_core::doctor::report::exit_code(&results),
            0,
            "{results:#?}"
        );
        assert!(results.iter().any(|r| r.id == "kvm"));
        assert!(results.iter().any(|r| r.id == "libvirt"));
        assert!(results.iter().any(|r| r.id == "qemu-img"));
        assert!(results.iter().any(|r| r.id == "xorriso"));
        assert!(results.iter().any(|r| r.id == "swtpm"));
        assert!(results.iter().any(|r| r.id == "ovmf"));
        assert!(results.iter().any(|r| r.id == "libvirt-network"));
        assert!(results.iter().any(|r| r.id == "docker-user"));
        assert!(results.iter().any(|r| r.id == "save-space"));
    }

    #[test]
    fn detects_missing_kvm_docker_block_and_low_save_space() {
        let mut f = healthy_facts();
        f.kvm = DevAccess::Missing;
        f.iptables_docker_user = Cmd::ok("-A DOCKER-USER -j RETURN\n");
        f.save_space.as_mut().unwrap().free_bytes = 4 << 30;

        let results = evaluate(&f);
        assert_eq!(lab_core::doctor::report::exit_code(&results), 2);
        assert_eq!(
            results.iter().find(|r| r.id == "kvm").unwrap().status,
            Status::Fail
        );
        assert_eq!(
            results
                .iter()
                .find(|r| r.id == "docker-user")
                .unwrap()
                .status,
            Status::Fail
        );
        assert_eq!(
            results
                .iter()
                .find(|r| r.id == "save-space")
                .unwrap()
                .status,
            Status::Warn
        );
    }

    #[test]
    fn polkit_unauthorized_error_is_classified_as_libvirt_auth_failure() {
        assert!(pkcheck_allows_virsh(&Cmd::ok("")));
        assert!(pkcheck_allows_virsh(&Cmd::NotFound));
        assert!(!pkcheck_allows_virsh(&Cmd::err(
            2,
            "Authorization requires authentication and -u wasn't passed."
        )));

        let mut f = healthy_facts();
        f.virsh_version = Cmd::err(1, POLKIT_UNAUTHORIZED_MSG);
        f.virsh_net_info = Cmd::err(1, POLKIT_UNAUTHORIZED_MSG);

        let results = evaluate(&f);
        let lv = results.iter().find(|r| r.id == "libvirt").unwrap();
        assert_eq!(lv.status, Status::Fail);
        assert!(
            lv.detail.contains("not authorized for qemu:///system"),
            "{}",
            lv.detail
        );
        assert!(
            lv.fix
                .as_deref()
                .unwrap()
                .contains("usermod -aG libvirt lab-node")
        );
        assert_eq!(
            results
                .iter()
                .find(|r| r.id == "libvirt-network")
                .unwrap()
                .status,
            Status::Warn
        );
    }

    #[test]
    fn swtpm_ldd_failure_warns_and_huge_meminfo_does_not_overflow() {
        let mut f = healthy_facts();
        f.swtpm_ldd = Cmd::TimedOut;
        f.meminfo = Some(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\n",
            u64::MAX / 2,
            u64::MAX / 4
        ));
        let results = evaluate(&f);
        assert_eq!(
            results.iter().find(|r| r.id == "swtpm").unwrap().status,
            Status::Warn
        );
        assert_eq!(
            results.iter().find(|r| r.id == "memory").unwrap().status,
            Status::Pass
        );
    }

    #[test]
    fn missing_xorriso_fails_with_distro_install_fix() {
        for (distro, expected_cmd) in [
            (Distro::Arch, "sudo pacman -S --needed xorriso"),
            (Distro::Debian, "sudo apt-get install -y xorriso"),
            (Distro::Fedora, "sudo dnf install -y xorriso"),
            (Distro::Other, "Install packages: xorriso (or xorriso)"),
        ] {
            let mut f = healthy_facts();
            f.distro = distro;
            f.xorriso = None;

            let results = evaluate(&f);
            assert_eq!(lab_core::doctor::report::exit_code(&results), 2);
            let check = results.iter().find(|r| r.id == "xorriso").unwrap();
            assert_eq!(check.status, Status::Fail);
            assert!(check.detail.contains("seed ISOs"), "{}", check.detail);
            assert_eq!(check.fix.as_deref(), Some(expected_cmd));
        }
    }

    #[test]
    fn inactive_updater_path_warns_without_hard_failing() {
        let mut f = healthy_facts();
        f.updater_path_active = Cmd::err(3, "inactive\n");
        let results = evaluate(&f);
        assert_eq!(lab_core::doctor::report::exit_code(&results), 1);
        let check = results.iter().find(|r| r.id == "remote-update").unwrap();
        assert_eq!(check.status, Status::Warn);
        assert!(check.fix.as_deref().unwrap().contains("service install"));
    }
}
