//! Pure evaluation: [`Facts`] → [`CheckResult`]s. No IO here.

use std::path::Path;

use super::parse::{self, CpuVendor, Distro};
use super::{Bootloader, CheckResult, Cmd, DevAccess, Facts, LabdProbe, SecureBootVars, Status};

pub const GIB: u64 = 1 << 30;
/// Free space on the data dir below which doctor warns.
pub const DISK_WARN_BYTES: u64 = 100 * GIB;
/// Free space on the data dir below which doctor fails.
pub const DISK_FAIL_BYTES: u64 = 20 * GIB;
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
    "iommu",
    "nvidia-gpu",
    "nvidia-container-toolkit",
    "tailscale",
    "docker",
    "disk-space",
    "filesystem",
    "storage-data",
    "storage-library",
    "storage-archive",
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

fn pass(id: &str, title: &str, detail: impl Into<String>) -> CheckResult {
    result(id, title, Status::Pass, detail.into(), None)
}

fn warn(id: &str, title: &str, detail: impl Into<String>, fix: impl Into<String>) -> CheckResult {
    result(id, title, Status::Warn, detail.into(), Some(fix.into()))
}

fn fail(id: &str, title: &str, detail: impl Into<String>, fix: impl Into<String>) -> CheckResult {
    result(id, title, Status::Fail, detail.into(), Some(fix.into()))
}

/// A package-install command for this distro.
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

fn relogin(user: &str, group: &str) -> String {
    format!("sudo usermod -aG {group} {user}, then log out and back in")
}

/// Human size, e.g. "155.7 GiB".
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

/// Free space → status: under 20 GiB fails, under 100 GiB warns.
pub fn disk_status(free_bytes: u64) -> Status {
    if free_bytes < DISK_FAIL_BYTES {
        Status::Fail
    } else if free_bytes < DISK_WARN_BYTES {
        Status::Warn
    } else {
        Status::Pass
    }
}

/// RAM → status: under 32 GiB total or under 8 GiB available warns. Never fails.
pub fn memory_status(m: parse::MemInfo) -> Status {
    if m.total_kib < RAM_WARN_TOTAL_KIB || m.available_kib < RAM_WARN_AVAILABLE_KIB {
        Status::Warn
    } else {
        Status::Pass
    }
}

/// Does this firmware file support Secure Boot (needed by Windows 11)?
pub fn is_secure_boot_firmware(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.contains("secboot") || name.contains(".ms.")
}

pub fn evaluate(f: &Facts) -> Vec<CheckResult> {
    let libvirt = libvirt(f);
    let libvirt_ok = libvirt.status == Status::Pass;
    let gpu_present = !matches!(f.nvidia_smi, Cmd::NotFound);
    let mut out = vec![
        cpu_virtualization(f),
        kvm(f),
        libvirt,
        libvirt_group(f, libvirt_ok),
        libvirt_network(f, libvirt_ok),
        swtpm(f),
        uefi_firmware(f),
        secure_boot_keys(f),
        tool(
            f,
            "qemu-img",
            f.qemu_img.as_deref(),
            "create and convert VM disk images",
            ("qemu-img", "qemu-utils", "qemu-img"),
        ),
        tool(
            f,
            "xorriso",
            f.xorriso.as_deref(),
            "build the small ISOs that carry unattended-install answers",
            ("xorriso", "xorriso", "xorriso"),
        ),
        docker_forward(f),
        iommu(f),
        nvidia_gpu(f),
        nvidia_container_toolkit(f, gpu_present),
        tailscale(f),
        docker(f),
        disk_space(f),
        filesystem(f),
    ];
    out.extend(storage(f));
    out.push(memory(f));
    out.push(labd(f));
    out
}

pub fn cpu_virtualization(f: &Facts) -> CheckResult {
    const ID: &str = "cpu-virtualization";
    const T: &str = "CPU virtualization";
    let Some(text) = f.cpuinfo.as_deref() else {
        return fail(
            ID,
            T,
            "Couldn't read /proc/cpuinfo.",
            "Run labctl doctor on the Linux host itself, not in a container.",
        );
    };
    match parse::cpu_virt_flag(text) {
        Some(flag) => pass(
            ID,
            T,
            format!(
                "{} is available, so VMs run at near-native speed.",
                flag.describe()
            ),
        ),
        None => {
            let what = match parse::cpu_vendor(text) {
                CpuVendor::Amd => "SVM Mode (AMD-V)",
                CpuVendor::Intel => "Intel Virtualization Technology (VT-x)",
                CpuVendor::Other => "hardware virtualization (VT-x / AMD-V)",
            };
            fail(
                ID,
                T,
                "The CPU doesn't offer hardware virtualization (no vmx/svm flag), so VMs can't use KVM.",
                format!(
                    "Reboot into the UEFI/BIOS setup and enable {what}. If this host is itself a VM, turn on nested virtualization in its hypervisor."
                ),
            )
        }
    }
}

pub fn kvm(f: &Facts) -> CheckResult {
    const ID: &str = "kvm";
    const T: &str = "KVM device";
    let module = match f.cpuinfo.as_deref().map(parse::cpu_vendor) {
        Some(CpuVendor::Amd) => "kvm_amd",
        _ => "kvm_intel",
    };
    match &f.kvm {
        DevAccess::Ok => pass(ID, T, format!("/dev/kvm exists and {} can use it.", f.user)),
        DevAccess::Missing => fail(
            ID,
            T,
            "/dev/kvm doesn't exist: the KVM kernel module isn't loaded.",
            format!(
                "sudo modprobe {module} (if that fails, enable virtualization in the UEFI/BIOS setup first)"
            ),
        ),
        DevAccess::Denied => fail(
            ID,
            T,
            format!("{} isn't allowed to open /dev/kvm.", f.user),
            relogin(&f.user, "kvm"),
        ),
        DevAccess::Other(e) => fail(
            ID,
            T,
            format!("Couldn't open /dev/kvm: {e}."),
            format!("sudo modprobe {module}, then run labctl doctor again"),
        ),
    }
}

pub fn libvirt(f: &Facts) -> CheckResult {
    const ID: &str = "libvirt";
    const T: &str = "libvirt";
    let start = "sudo systemctl enable --now libvirtd.service";
    match &f.virsh_version {
        Cmd::NotFound => fail(
            ID,
            T,
            "virsh isn't installed, so libvirt (the VM manager Testlab drives) is missing.",
            format!(
                "{} && {start}",
                install(
                    f.distro,
                    "libvirt qemu-base dnsmasq",
                    "libvirt-daemon-system qemu-system-x86",
                    "libvirt qemu-kvm"
                )
            ),
        ),
        Cmd::TimedOut => fail(
            ID,
            T,
            "virsh didn't answer within 5 seconds: libvirtd may be stuck.",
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
                    format!("libvirt{lib} is running and qemu:///system is reachable{hyp}."),
                );
            }
            let text = c.text().to_ascii_lowercase();
            if text.contains("permission denied")
                || text.contains("authentication")
                || text.contains("access denied")
                || text.contains("polkit")
            {
                fail(
                    ID,
                    T,
                    format!(
                        "libvirt is running, but {} isn't allowed to manage system VMs (qemu:///system).",
                        f.user
                    ),
                    relogin(&f.user, "libvirt"),
                )
            } else if text.contains("no such file")
                || text.contains("failed to connect socket")
                || text.contains("connection refused")
            {
                fail(
                    ID,
                    T,
                    "libvirtd isn't running, so VMs can't be managed.",
                    start,
                )
            } else {
                fail(
                    ID,
                    T,
                    format!("Couldn't reach qemu:///system: {}", c.first_error_line()),
                    "Look at `journalctl -u libvirtd -b` for the cause, then `sudo systemctl restart libvirtd.service`",
                )
            }
        }
    }
}

pub fn libvirt_group(f: &Facts, libvirt_ok: bool) -> CheckResult {
    const ID: &str = "libvirt-group";
    const T: &str = "libvirt group";
    if f.uid == 0 && !f.via_sudo {
        return pass(ID, T, "Running as root, which can always manage VMs.");
    }
    let Some(g) = f
        .etc_group
        .as_deref()
        .and_then(|t| parse::group_entry(t, "libvirt"))
    else {
        return warn(
            ID,
            T,
            "There's no 'libvirt' group on this host, so non-root users can't manage VMs.",
            format!(
                "Install libvirt (it creates the group): {}",
                install(f.distro, "libvirt", "libvirt-daemon-system", "libvirt")
            ),
        );
    };
    let member = g.members.contains(&f.user) || f.user_primary_gid == Some(g.gid);
    if !member {
        let detail = format!(
            "{} isn't in the 'libvirt' group, so they can't manage VMs without sudo.",
            f.user
        );
        let fix = relogin(&f.user, "libvirt");
        return if libvirt_ok {
            warn(ID, T, detail, fix)
        } else {
            fail(ID, T, detail, fix)
        };
    }
    if !f.via_sudo && !f.process_gids.contains(&g.gid) {
        return warn(
            ID,
            T,
            format!(
                "{} was added to the 'libvirt' group, but this login session started before that, so it doesn't count yet.",
                f.user
            ),
            "Log out and back in (or run `newgrp libvirt` in this terminal)",
        );
    }
    pass(ID, T, format!("{} is in the 'libvirt' group.", f.user))
}

pub fn libvirt_network(f: &Facts, libvirt_ok: bool) -> CheckResult {
    const ID: &str = "libvirt-network";
    const T: &str = "Default VM network";
    let virsh = "sudo virsh -c qemu:///system";
    if let Some(out) = f.virsh_net_info.success() {
        return match parse::virsh_net_info(out) {
            Some(n) if n.active && n.autostart => pass(
                ID,
                T,
                format!(
                    "The 'default' NAT network is active and starts at boot (bridge {}).",
                    n.bridge.as_deref().unwrap_or("virbr0")
                ),
            ),
            Some(n) if !n.active => fail(
                ID,
                T,
                "The 'default' network isn't running, so new VMs would have no network.",
                if n.autostart {
                    format!("{virsh} net-start default")
                } else {
                    format!("{virsh} net-start default && {virsh} net-autostart default")
                },
            ),
            Some(_) => warn(
                ID,
                T,
                "The 'default' network is running but won't start again after a reboot.",
                format!("{virsh} net-autostart default"),
            ),
            None => warn(
                ID,
                T,
                "Couldn't understand the output of `virsh net-info default`.",
                format!(
                    "Run `{virsh} net-info default` and check that Active and Autostart are both yes"
                ),
            ),
        };
    }
    if !libvirt_ok {
        return warn(
            ID,
            T,
            "Skipped: libvirt isn't reachable (see the libvirt check).",
            "Fix the libvirt check, then run labctl doctor again",
        );
    }
    let text = f.virsh_net_info.text().to_ascii_lowercase();
    if text.contains("not found") || text.contains("no network with matching name") {
        fail(
            ID,
            T,
            "There's no libvirt network called 'default', so new VMs would have no network.",
            match f.distro {
                // Arch ships the definition in /etc (net-undefine deletes it; reinstalling restores it).
                Distro::Arch => format!(
                    "sudo pacman -S libvirt && sudo systemctl restart libvirtd && {virsh} net-start default && {virsh} net-autostart default"
                ),
                _ => format!(
                    "{virsh} net-define /usr/share/libvirt/networks/default.xml && {virsh} net-start default && {virsh} net-autostart default"
                ),
            },
        )
    } else {
        warn(
            ID,
            T,
            format!(
                "Couldn't check the 'default' network: {}",
                f.virsh_net_info.first_error_line()
            ),
            format!("Run `{virsh} net-info default` to see what's wrong"),
        )
    }
}

pub fn swtpm(f: &Facts) -> CheckResult {
    const ID: &str = "swtpm";
    const T: &str = "swtpm (virtual TPM)";
    let pkgs = install(f.distro, "swtpm", "swtpm swtpm-tools", "swtpm swtpm-tools");
    let Some(path) = f.swtpm.as_deref() else {
        return fail(
            ID,
            T,
            "swtpm isn't installed. Windows 11 VMs need it for their virtual TPM chip.",
            pkgs,
        );
    };
    let path = path.display();
    let missing = match &f.swtpm_ldd {
        Cmd::Exited { stdout, stderr, .. } => {
            let mut m = parse::ldd_missing(stdout);
            m.extend(parse::ldd_missing(stderr));
            m
        }
        Cmd::NotFound => {
            return warn(
                ID,
                T,
                format!(
                    "swtpm is installed at {path}, but ldd isn't available to check its libraries."
                ),
                install(f.distro, "glibc", "libc-bin", "glibc-common"),
            );
        }
        other => {
            return warn(
                ID,
                T,
                format!(
                    "swtpm is installed at {path}, but its libraries couldn't be checked: {}.",
                    other.first_error_line()
                ),
                format!("Run `ldd {path}` and look for \"not found\""),
            );
        }
    };
    if !missing.is_empty() {
        let fix = match f.distro {
            Distro::Arch => {
                "sudo pacman -Syu, then reboot (a partial upgrade left swtpm without its libraries)"
                    .to_owned()
            }
            Distro::Debian => {
                "sudo apt full-upgrade && sudo apt install --reinstall swtpm".to_owned()
            }
            Distro::Fedora => "sudo dnf upgrade --refresh && sudo dnf reinstall swtpm".to_owned(),
            Distro::Other => "Fully upgrade the system, reinstall swtpm, then reboot".to_owned(),
        };
        return fail(
            ID,
            T,
            format!(
                "swtpm can't start: missing {}. Windows 11 VMs won't boot until this is fixed.",
                missing.join(", ")
            ),
            fix,
        );
    }
    if f.swtpm_setup.is_none() {
        return fail(
            ID,
            T,
            "swtpm is installed but swtpm_setup isn't; libvirt needs both for a virtual TPM.",
            pkgs,
        );
    }
    pass(
        ID,
        T,
        format!("{path} and all its libraries are present (Windows 11 needs it for TPM 2.0)."),
    )
}

pub fn uefi_firmware(f: &Facts) -> CheckResult {
    const ID: &str = "uefi-firmware";
    const T: &str = "UEFI firmware (OVMF)";
    let pkgs = install(f.distro, "edk2-ovmf", "ovmf", "edk2-ovmf");
    if let Some(p) = f.firmware.iter().find(|p| is_secure_boot_firmware(p)) {
        return pass(
            ID,
            T,
            format!(
                "Secure Boot capable UEFI firmware found at {} (Windows 11 needs Secure Boot).",
                p.display()
            ),
        );
    }
    match f.firmware.first() {
        Some(p) => warn(
            ID,
            T,
            format!(
                "UEFI firmware found at {}, but no Secure Boot build. Linux VMs will work; Windows 11 won't install.",
                p.display()
            ),
            pkgs,
        ),
        None => fail(
            ID,
            T,
            "No OVMF UEFI firmware found. Modern VMs (Windows 11, most Linux) need it to boot.",
            pkgs,
        ),
    }
}

/// WP-24: do new Windows machines get Secure Boot with Microsoft's keys?
pub fn secure_boot_keys(f: &Facts) -> CheckResult {
    const ID: &str = "secure-boot-keys";
    const T: &str = "Secure Boot keys";
    match &f.secure_boot_vars {
        SecureBootVars::Distro(p) => pass(
            ID,
            T,
            format!(
                "The firmware package has a template with Microsoft's keys ({}): new Windows machines boot with Secure Boot on.",
                p.display()
            ),
        ),
        SecureBootVars::Testlab { made: Some(p), .. } => pass(
            ID,
            T,
            format!(
                "labd made a template with Microsoft's keys ({}): new Windows machines boot with Secure Boot on. Machines created before keep Secure Boot in setup mode.",
                p.display()
            ),
        ),
        SecureBootVars::Testlab {
            template,
            made: None,
        } => pass(
            ID,
            T,
            format!(
                "The firmware package's template ({}) has no keys; labd adds Microsoft's keys to a copy in its data folder when it starts (secure_boot_keys = true, the default).",
                template.display()
            ),
        ),
        SecureBootVars::Missing => warn(
            ID,
            T,
            "No Secure Boot firmware template found, so Windows machines can't boot with Secure Boot.",
            install(f.distro, "edk2-ovmf", "ovmf", "edk2-ovmf"),
        ),
    }
}

fn tool(
    f: &Facts,
    name: &str,
    path: Option<&Path>,
    purpose: &str,
    pkgs: (&str, &str, &str),
) -> CheckResult {
    let id = name;
    match path {
        Some(p) => pass(
            id,
            name,
            format!(
                "{} is installed (Testlab uses it to {purpose}).",
                p.display()
            ),
        ),
        None => fail(
            id,
            name,
            format!("{name} isn't installed. Testlab needs it to {purpose}."),
            install(f.distro, pkgs.0, pkgs.1, pkgs.2),
        ),
    }
}

pub fn docker_forward(f: &Facts) -> CheckResult {
    const ID: &str = "docker-forward";
    const T: &str = "Docker vs VM networking";
    if f.docker_bin.is_none() {
        return pass(
            ID,
            T,
            "Docker isn't installed, so it can't block VM network traffic.",
        );
    }
    let add_rules = "sudo iptables -I DOCKER-USER -i virbr0 -j ACCEPT && sudo iptables -I DOCKER-USER -o virbr0 -j ACCEPT";
    let hook_ok = f
        .libvirt_hook
        .as_deref()
        .is_some_and(|h| h.contains("DOCKER-USER") && h.contains("virbr0"));
    let rules = f.iptables_docker_user.success();
    let rules_ok = rules.is_some_and(|r| parse::iptables_allows_iface(r, "virbr0"));
    let policy = f
        .iptables_forward
        .success()
        .and_then(|r| parse::iptables_policy(r, "FORWARD"));
    let unreadable = parse::needs_root(&f.iptables_docker_user.text())
        || matches!(f.iptables_docker_user, Cmd::NotFound);

    if rules_ok {
        let hook = if hook_ok {
            ", and the libvirt hook keeps it that way after reboots"
        } else {
            ""
        };
        return pass(
            ID,
            T,
            format!("Docker's firewall (DOCKER-USER) lets VM traffic on virbr0 through{hook}."),
        );
    }
    if policy.as_deref() == Some("ACCEPT") {
        return pass(
            ID,
            T,
            "The firewall's FORWARD policy is ACCEPT, so Docker isn't blocking VM traffic.",
        );
    }
    if hook_ok {
        if rules.is_some() {
            // Readable, hook present, rules missing: the network started before the hook existed.
            return warn(
                ID,
                T,
                "The libvirt hook is installed, but its DOCKER-USER rules aren't loaded yet, so VMs may have no internet.",
                add_rules,
            );
        }
        return pass(
            ID,
            T,
            "The libvirt hook (/etc/libvirt/hooks/network) lets VM traffic through Docker's firewall each time the network starts. Run `sudo labctl doctor` to verify the live rules.",
        );
    }
    if unreadable {
        return warn(
            ID,
            T,
            "Docker is installed and its firewall can silently block VM internet access, but checking the rules needs root.",
            "Run `sudo labctl doctor` for this check",
        );
    }
    fail(
        ID,
        T,
        "Docker's firewall drops forwarded traffic, so VMs get an IP address but no internet.",
        format!(
            "{add_rules}; to keep them across reboots and Docker restarts, run deploy/install.sh (it installs testlab-docker-user.service)"
        ),
    )
}

pub fn iommu(f: &Facts) -> CheckResult {
    const ID: &str = "iommu";
    const T: &str = "IOMMU";
    if f.iommu_active {
        return pass(
            ID,
            T,
            "IOMMU is on, so PCI devices can be passed through to VMs if you ever need it.",
        );
    }
    let amd = matches!(
        f.cpuinfo.as_deref().map(parse::cpu_vendor),
        Some(CpuVendor::Amd)
    );
    let param = if amd {
        "amd_iommu=on iommu=pt"
    } else {
        "intel_iommu=on iommu=pt"
    };
    let fix = match f.bootloader {
        Bootloader::SystemdBoot => format!(
            "Add `{param}` to the `options` line of your boot entry in /boot/loader/entries/, then reboot"
        ),
        Bootloader::Grub => format!(
            "Add `{param}` to GRUB_CMDLINE_LINUX_DEFAULT in /etc/default/grub, run `sudo grub-mkconfig -o /boot/grub/grub.cfg`, then reboot"
        ),
        Bootloader::Unknown => format!("Add `{param}` to the kernel command line, then reboot"),
    };
    warn(
        ID,
        T,
        "IOMMU is off. That's fine unless you want to pass a physical PCI device (GPU, USB controller) straight into a VM.",
        fix,
    )
}

fn driver_fix(d: Distro) -> String {
    match d {
        Distro::Arch => "If this host has an NVIDIA GPU: sudo pacman -S --needed nvidia-open-dkms nvidia-utils, then reboot".into(),
        Distro::Debian => "If this host has an NVIDIA GPU: sudo apt install nvidia-driver (Ubuntu: sudo ubuntu-drivers install), then reboot".into(),
        Distro::Fedora => "If this host has an NVIDIA GPU: enable RPM Fusion, sudo dnf install akmod-nvidia, then reboot".into(),
        Distro::Other => "If this host has an NVIDIA GPU, install the NVIDIA driver, then reboot".into(),
    }
}

pub fn nvidia_gpu(f: &Facts) -> CheckResult {
    const ID: &str = "nvidia-gpu";
    const T: &str = "NVIDIA GPU";
    let c = &f.nvidia_smi;
    match c {
        Cmd::NotFound => warn(
            ID,
            T,
            "No NVIDIA driver found (nvidia-smi is missing). GPU desktops won't be available; everything else works.",
            driver_fix(f.distro),
        ),
        Cmd::TimedOut => warn(
            ID,
            T,
            "nvidia-smi didn't answer within 5 seconds; the driver may be hung.",
            "Check `sudo dmesg | grep -i nvidia`; a reboot usually clears it",
        ),
        Cmd::SpawnError(e) => warn(
            ID,
            T,
            format!("Couldn't run nvidia-smi: {e}."),
            driver_fix(f.distro),
        ),
        Cmd::Exited { .. } => {
            let Some(out) = c.success() else {
                let text = c.text().to_ascii_lowercase();
                return if text.contains("version mismatch") {
                    warn(
                        ID,
                        T,
                        "The NVIDIA driver was upgraded but the old kernel module is still loaded.",
                        "Reboot the host",
                    )
                } else {
                    warn(
                        ID,
                        T,
                        format!("nvidia-smi failed: {}", c.first_error_line()),
                        "Check the driver is loaded (`lsmod | grep nvidia`); reinstall it or reboot",
                    )
                };
            };
            let info = parse::nvidia_smi_q(out);
            if info.gpus.is_empty() {
                return warn(
                    ID,
                    T,
                    "The NVIDIA driver is installed but found no GPU.",
                    "Check `lspci | grep -i nvidia`; reseat or re-enable the card in the UEFI/BIOS setup",
                );
            }
            let names: Vec<&str> = info.gpus.iter().map(|g| g.name.as_str()).collect();
            let names = names.join(", ");
            let driver = info.driver_version.as_deref().unwrap_or("unknown");
            if info.gpus.iter().any(|g| g.nvenc == Some(true)) {
                pass(
                    ID,
                    T,
                    format!(
                        "{names}, driver {driver}, with NVENC hardware video encoding for GPU desktops."
                    ),
                )
            } else if info.gpus.iter().all(|g| g.nvenc == Some(false)) {
                warn(
                    ID,
                    T,
                    format!(
                        "{names} (driver {driver}) has no NVENC encoder, so GPU desktops would stream with slower CPU encoding."
                    ),
                    "Use a GPU with NVENC (GeForce, RTX or Quadro cards) for GPU desktops",
                )
            } else {
                warn(
                    ID,
                    T,
                    format!(
                        "{names}, driver {driver}, but couldn't tell whether NVENC is available."
                    ),
                    "Run `nvidia-smi -q -d ENCODER_STATS` and check that Active Sessions is a number, not N/A",
                )
            }
        }
    }
}

pub fn nvidia_container_toolkit(f: &Facts, gpu_present: bool) -> CheckResult {
    const ID: &str = "nvidia-container-toolkit";
    const T: &str = "NVIDIA container toolkit";
    let runtime = f
        .docker_info
        .success()
        .and_then(parse::docker_info)
        .is_some_and(|d| d.runtimes.iter().any(|r| r == "nvidia"));
    if f.nvidia_ctk.is_some() || runtime {
        let mut parts = Vec::new();
        if f.nvidia_ctk.is_some() {
            parts.push("nvidia-ctk is installed".to_owned());
        }
        if runtime {
            parts.push("Docker has the nvidia runtime".to_owned());
        }
        if let Some(cdi) = f.cdi_specs.first() {
            parts.push(format!("CDI spec at {}", cdi.display()));
        }
        return pass(
            ID,
            T,
            format!("{}, so containers can use the GPU.", parts.join("; ")),
        );
    }
    if !gpu_present {
        return warn(
            ID,
            T,
            "Skipped: there's no NVIDIA driver, so containers can't use a GPU yet.",
            "Install the NVIDIA driver first (see the NVIDIA GPU check)",
        );
    }
    let configure =
        "sudo nvidia-ctk runtime configure --runtime=docker && sudo systemctl restart docker";
    let fix = match f.distro {
        Distro::Arch => format!("sudo pacman -S --needed nvidia-container-toolkit && {configure}"),
        _ => format!(
            "Add NVIDIA's container toolkit repository (see NVIDIA's install guide), install nvidia-container-toolkit, then {configure}"
        ),
    };
    warn(
        ID,
        T,
        "The NVIDIA container toolkit isn't installed, so GPU Linux desktops (containers) can't use the GPU.",
        fix,
    )
}

pub fn tailscale(f: &Facts) -> CheckResult {
    const ID: &str = "tailscale";
    const T: &str = "Tailscale";
    let c = &f.tailscale_status;
    let up = "sudo tailscale up";
    match c {
        Cmd::NotFound => fail(ID, T,
            "Tailscale isn't installed. The portal is reached over it, and labd uses it to identify users.",
            match f.distro {
                Distro::Arch => "sudo pacman -S --needed tailscale && sudo systemctl enable --now tailscaled && sudo tailscale up".to_owned(),
                _ => "curl -fsSL https://tailscale.com/install.sh | sh && sudo tailscale up".to_owned(),
            }),
        Cmd::TimedOut => fail(ID, T, "`tailscale status` didn't answer within 5 seconds.", "sudo systemctl restart tailscaled"),
        Cmd::SpawnError(e) => fail(ID, T, format!("Couldn't run tailscale: {e}."), "sudo systemctl enable --now tailscaled"),
        Cmd::Exited { stdout, .. } => {
            // `tailscale status --json` prints JSON even when it exits non-zero.
            let Some(st) = parse::tailscale_status(stdout) else {
                let text = c.text().to_ascii_lowercase();
                return if text.contains("failed to connect") || text.contains("doesn't appear to be running") || text.contains("connection refused") {
                    fail(ID, T, "tailscaled (the Tailscale service) isn't running.", "sudo systemctl enable --now tailscaled")
                } else {
                    fail(ID, T, format!("`tailscale status` failed: {}", c.first_error_line()), "sudo systemctl restart tailscaled")
                };
            };
            match st.backend_state.as_str() {
                "Running" => {
                    let host = st.self_node.as_ref().map(|s| s.host_name.as_str()).filter(|h| !h.is_empty()).unwrap_or("this host");
                    let ip = st.ips.iter().flatten().next().map(|ip| format!(" ({ip})")).unwrap_or_default();
                    if f.tailscale_socket_present {
                        pass(ID, T, format!("Connected to the tailnet as {host}{ip}; labd can identify users via {}.", f.tailscale_socket.display()))
                    } else {
                        warn(ID, T,
                            format!("Tailscale is connected, but its LocalAPI socket {} is missing, so labd can't tell who is calling.", f.tailscale_socket.display()),
                            "If tailscaled uses another socket, set tailscale_socket in /etc/labd/labd.toml; otherwise sudo systemctl restart tailscaled")
                    }
                }
                "NeedsLogin" => fail(ID, T, "This host isn't logged in to Tailscale.", up),
                "NeedsMachineAuth" => fail(ID, T, "This host is waiting for an admin to approve it on the tailnet.", "Approve it in the Tailscale admin console (Machines page)"),
                "Stopped" => fail(ID, T, "Tailscale is installed but switched off.", up),
                other => warn(ID, T, format!("Tailscale is in state '{other}'."), up),
            }
        }
    }
}

pub fn docker(f: &Facts) -> CheckResult {
    const ID: &str = "docker";
    const T: &str = "Docker";
    let start = "sudo systemctl enable --now docker";
    if f.docker_bin.is_none() {
        return warn(
            ID,
            T,
            "Docker isn't installed. Testlab needs it later for browser consoles (guacd) and GPU desktops.",
            format!(
                "{} && {start}",
                install(f.distro, "docker", "docker.io", "moby-engine")
            ),
        );
    }
    let c = &f.docker_info;
    if let Some(info) = c.success().and_then(parse::docker_info) {
        return pass(
            ID,
            T,
            format!(
                "Docker {} is running and {} can use it.",
                info.server_version, f.user
            ),
        );
    }
    if matches!(c, Cmd::TimedOut) {
        return warn(
            ID,
            T,
            "`docker info` didn't answer within 5 seconds.",
            "sudo systemctl restart docker",
        );
    }
    let text = c.text().to_ascii_lowercase();
    if text.contains("permission denied") {
        warn(
            ID,
            T,
            format!("Docker is running but {} isn't allowed to use it.", f.user),
            relogin(&f.user, "docker"),
        )
    } else if text.contains("cannot connect") || text.contains("is the docker daemon running") {
        warn(ID, T, "Docker is installed but not running.", start)
    } else {
        warn(
            ID,
            T,
            format!("`docker info` failed: {}", c.first_error_line()),
            format!("Check `systemctl status docker`, then {start}"),
        )
    }
}

pub fn disk_space(f: &Facts) -> CheckResult {
    const ID: &str = "disk-space";
    const T: &str = "Disk space";
    let d = match &f.disk {
        Ok(d) => d,
        Err(e) => {
            return fail(
                ID,
                T,
                format!("Couldn't check free space: {e}."),
                "Check that the data dir's disk is mounted, or pass --data-dir",
            );
        }
    };
    let dir = d.data_dir.display();
    let status = disk_status(d.free_bytes);
    let mut detail = format!(
        "{} free of {} for VM disks in {dir}.",
        fmt_bytes(d.free_bytes),
        fmt_bytes(d.total_bytes)
    );
    if !d.exists {
        detail = format!(
            "{} free of {} on {} ({dir} doesn't exist yet).",
            fmt_bytes(d.free_bytes),
            fmt_bytes(d.total_bytes),
            d.probed.display()
        );
    }
    let more = "Free up space there, or point labd at a bigger disk (data_dir in /etc/labd/labd.toml, and --data-dir here)";
    match status {
        Status::Fail => fail(
            ID,
            T,
            format!("{detail} Under 20 GiB: not enough for even one Windows VM."),
            more,
        ),
        Status::Warn => warn(
            ID,
            T,
            format!("{detail} Under 100 GiB fits only a few VMs."),
            more,
        ),
        Status::Pass if !d.exists => warn(
            ID,
            T,
            detail,
            format!("sudo install -d -o {} {dir}", f.user),
        ),
        Status::Pass => pass(ID, T, detail),
    }
}

pub fn filesystem(f: &Facts) -> CheckResult {
    const ID: &str = "filesystem";
    const T: &str = "Filesystem";
    let probed = f.disk.as_ref().map(|d| d.probed.clone()).ok();
    let mount = probed
        .as_deref()
        .zip(f.mounts.as_deref())
        .and_then(|(p, m)| parse::mount_for(m, p));
    let Some(m) = mount else {
        return pass(
            ID,
            T,
            "Couldn't tell the data dir's filesystem type (informational only).",
        );
    };
    let mp = m.mount_point.display();
    let detail = match m.fstype.as_str() {
        "xfs" => format!(
            "XFS on {mp}: good. Full disk copies can be instant reflinks (XFS made with reflink=1, the default)."
        ),
        "btrfs" => format!(
            "btrfs on {mp}: good. Full disk copies are instant reflinks; consider `chattr +C` on the images folder to avoid copy-on-write slowdowns."
        ),
        fs => format!(
            "{fs} on {mp}: works. Linked clones are fast anyway; XFS (reflink) or btrfs would also make full disk copies instant."
        ),
    };
    pass(ID, T, detail)
}

/// Under this much free, a library/archive location warns.
pub const STORAGE_WARN_BYTES: u64 = 20 * GIB;

/// One check per storage location (data, library, archive): exists, writable by the labd
/// user, its drive mounted (if it's on one), free space, and for the data folder whether
/// it's on a spinning or USB disk (VM disks there are painfully slow).
pub fn storage(f: &Facts) -> Vec<CheckResult> {
    ["data", "library", "archive"]
        .iter()
        .map(|k| match f.storage.iter().find(|s| s.kind == *k) {
            Some(s) => storage_location(s),
            None => pass(&format!("storage-{k}"), &storage_title(k), "Not checked."),
        })
        .collect()
}

fn storage_title(kind: &str) -> String {
    match kind {
        "data" => "Storage: data folder (VM disks)".into(),
        "library" => "Storage: library (ISOs)".into(),
        _ => "Storage: archive".into(),
    }
}

fn storage_location(s: &crate::doctor::StorageFacts) -> CheckResult {
    let id = format!("storage-{}", s.kind);
    let t = storage_title(s.kind);
    let dir = s.path.display();
    let key = format!("{}_dir", s.kind);
    let who = s.labd_user.clone().unwrap_or_else(|| "you".into());
    let owner = s.labd_user.as_deref().unwrap_or("labd");
    if let (Some(m), Some(false)) = (&s.mount, s.mounted) {
        let detail = format!(
            "{dir} is on the drive at {}, which isn't mounted: {} can't be used until it is (labd keeps running and says so).",
            m.display(),
            if s.kind == "library" {
                "ISOs there"
            } else {
                "archives and backups there"
            }
        );
        let fix = format!(
            "Plug the drive in and run `sudo mount {0}` (it should be in /etc/fstab with `nofail`). Keep the empty mountpoint immutable so nothing is written there by mistake: `sudo chattr +i {0}` while unmounted (docs/storage.md).",
            m.display()
        );
        return warn(&id, &t, detail, fix);
    }
    let mut parts = vec![];
    if let (Some(free), Some(total)) = (s.free_bytes, s.total_bytes) {
        parts.push(format!("{} free of {}", fmt_bytes(free), fmt_bytes(total)));
    }
    if let Some(d) = &s.device {
        let mut kind = vec![];
        if s.usb == Some(true) {
            kind.push("USB");
        }
        match s.rotational {
            Some(true) => kind.push("spinning disk"),
            Some(false) => kind.push("SSD/NVMe"),
            None => {}
        }
        parts.push(if kind.is_empty() {
            format!("on {d}")
        } else {
            format!("on {d} ({})", kind.join(", "))
        });
    }
    let facts = if parts.is_empty() {
        String::new()
    } else {
        format!(" {}.", parts.join(", "))
    };
    if !s.exists {
        if s.writable == Some(false) {
            return fail(
                &id,
                &t,
                format!("{dir} doesn't exist and {who} can't create it.{facts}"),
                format!("sudo install -d -o {owner} -g {owner} {dir}"),
            );
        }
        if !s.default_location {
            return warn(
                &id,
                &t,
                format!("{dir} ({key} in labd.toml) doesn't exist yet.{facts}"),
                format!(
                    "sudo install -d -o {owner} -g {owner} {dir}, then re-run `sudo deploy/install.sh --skip-build` so labd may write there"
                ),
            );
        }
        return pass(
            &id,
            &t,
            format!("{dir} will be created when first needed.{facts}"),
        );
    }
    if s.writable == Some(false) {
        return fail(
            &id,
            &t,
            format!("{dir} isn't writable by {who}.{facts}"),
            format!("sudo chown {owner}:{owner} {dir}"),
        );
    }
    if s.kind == "data" && (s.rotational == Some(true) || s.usb == Some(true)) {
        return warn(
            &id,
            &t,
            format!(
                "{dir} holds VM disks and golden images, but it's on a {} disk.{facts} Machines will be slow.",
                if s.usb == Some(true) {
                    "USB"
                } else {
                    "spinning"
                }
            ),
            "Move the data folder to an SSD/NVMe: `sudo systemctl stop labd`, then `sudo labctl migrate-storage --data-dir /new/path` (docs/storage.md). ISOs and archives can stay on the slower disk (library_dir, archive_dir).",
        );
    }
    if s.kind != "data"
        && let Some(free) = s.free_bytes
        && free < STORAGE_WARN_BYTES
    {
        return warn(
            &id,
            &t,
            format!("{dir}: only {} free.{facts}", fmt_bytes(free)),
            format!(
                "Free up space there, or move it to a bigger disk: `sudo labctl migrate-storage --{} /new/path` (docs/storage.md)",
                key.replace('_', "-")
            ),
        );
    }
    pass(&id, &t, format!("{dir}: writable by {who}.{facts}"))
}

pub fn memory(f: &Facts) -> CheckResult {
    const ID: &str = "memory";
    const T: &str = "Memory";
    let Some(m) = f.meminfo.as_deref().and_then(parse::meminfo) else {
        return warn(
            ID,
            T,
            "Couldn't read /proc/meminfo.",
            "Run labctl doctor on the Linux host itself",
        );
    };
    let kib = |k: u64| fmt_bytes(k * 1024);
    let base = format!(
        "{} total, {} available.",
        kib(m.total_kib),
        kib(m.available_kib)
    );
    let ksm_on = f.ksm_run.as_deref().map(str::trim) == Some("1");
    let ksm = if ksm_on {
        " KSM is on, so similar VMs share identical memory pages.".to_owned()
    } else {
        " Tip: with many Windows VMs, turning on KSM lets them share identical memory pages (echo 1 | sudo tee /sys/kernel/mm/ksm/run).".to_owned()
    };
    match memory_status(m) {
        Status::Pass => pass(ID, T, format!("{base}{ksm}")),
        _ if m.total_kib < RAM_WARN_TOTAL_KIB => warn(
            ID,
            T,
            format!("{base} Under 32 GiB fits only a few Windows VMs (each wants 4-8 GiB)."),
            if ksm_on {
                "Add RAM, or plan on running only a few VMs at once".to_owned()
            } else {
                "Turn on KSM to stretch it: echo 1 | sudo tee /sys/kernel/mm/ksm/run (and consider adding RAM)".to_owned()
            },
        ),
        _ => warn(
            ID,
            T,
            format!("{base} Little is free right now, so few VMs can start."),
            "Stop unused VMs or other memory-hungry services",
        ),
    }
}

pub fn labd(f: &Facts) -> CheckResult {
    const ID: &str = "labd";
    const T: &str = "labd (portal daemon)";
    let url = &f.labd_url;
    match &f.labd {
        LabdProbe::Http { status: 200, body }
            if parse::labd_health(body).is_some_and(|h| h.status == "ok") =>
        {
            let v = parse::labd_health(body)
                .map(|h| h.version)
                .unwrap_or_default();
            pass(ID, T, format!("labd {v} is running at {url}."))
        }
        LabdProbe::Http { status, .. } => warn(
            ID,
            T,
            format!("Something answered at {url} (HTTP {status}), but it isn't a healthy labd."),
            "Check the --url, and what's listening on that port: ss -ltnp",
        ),
        LabdProbe::Unreachable(e) => warn(
            ID,
            T,
            format!("labd isn't running at {url} ({e}). That's expected until you start it."),
            "Start it: cargo run -p labd (development) or sudo systemctl start labd (installed)",
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::doctor::DiskFacts;

    /// A healthy host, built from fixture strings. Tests break one thing at a time.
    pub fn healthy() -> Facts {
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
            iommu_active: true,
            bootloader: Bootloader::SystemdBoot,
            nvidia_smi: Cmd::ok(crate::doctor::fixtures::NVIDIA_SMI_Q),
            nvidia_ctk: Some("/usr/bin/nvidia-ctk".into()),
            cdi_specs: vec!["/var/run/cdi/nvidia.yaml".into()],
            tailscale_status: Cmd::ok(crate::doctor::fixtures::TAILSCALE_RUNNING),
            tailscale_socket: "/var/run/tailscale/tailscaled.sock".into(),
            tailscale_socket_present: true,
            disk: Ok(DiskFacts {
                data_dir: "/srv/data".into(),
                exists: true,
                probed: "/srv/data".into(),
                free_bytes: 500 * GIB,
                total_bytes: 1000 * GIB,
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
        }
    }

    fn get<'a>(rs: &'a [CheckResult], id: &str) -> &'a CheckResult {
        rs.iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no check {id}"))
    }

    fn one(f: &Facts, id: &str) -> CheckResult {
        get(&evaluate(f), id).clone()
    }

    #[test]
    fn healthy_host_all_pass_in_stable_order() {
        let rs = evaluate(&healthy());
        let ids: Vec<&str> = rs.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, CHECK_IDS);
        for r in &rs {
            assert_eq!(r.status, Status::Pass, "{r:?}");
            assert!(r.fix.is_none());
            assert!(!r.detail.is_empty());
        }
        assert!(get(&rs, "filesystem").detail.starts_with("XFS on /srv"));
        assert!(
            get(&rs, "nvidia-gpu")
                .detail
                .contains("NVIDIA RTX A6000, driver 620.73.04")
        );
        assert!(
            get(&rs, "tailscale")
                .detail
                .contains("tumbleweed (100.72.124.41)")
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
        f.iommu_active = false;
        f.nvidia_smi = Cmd::NotFound;
        f.nvidia_ctk = None;
        f.docker_bin = None;
        f.tailscale_status = Cmd::NotFound;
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
        assert!(
            get(&rs, "iommu")
                .fix
                .as_deref()
                .unwrap()
                .contains("amd_iommu=on")
        );
    }

    fn exit_code_of(rs: &[CheckResult]) -> i32 {
        crate::doctor::exit_code(rs)
    }

    fn loc(kind: &'static str, path: &str) -> crate::doctor::StorageFacts {
        crate::doctor::StorageFacts {
            kind,
            path: path.into(),
            default_location: false,
            mount: None,
            mounted: None,
            exists: true,
            labd_user: Some("labd".into()),
            writable: Some(true),
            free_bytes: Some(500 * GIB),
            total_bytes: Some(1000 * GIB),
            device: Some("nvme0n1".into()),
            rotational: Some(false),
            usb: Some(false),
        }
    }

    #[test]
    fn storage_locations() {
        let mut f = healthy();
        f.storage = vec![
            loc("data", "/srv/data"),
            loc("library", "/srv/data/images/iso"),
            loc("archive", "/srv/data/archive"),
        ];
        for k in ["storage-data", "storage-library", "storage-archive"] {
            assert_eq!(one(&f, k).status, Status::Pass, "{:?}", one(&f, k));
        }
        assert!(one(&f, "storage-data").detail.contains("SSD/NVMe"));

        // data_dir on a USB spinning disk: warn, with the migrate command.
        f.storage[0].rotational = Some(true);
        f.storage[0].usb = Some(true);
        f.storage[0].device = Some("sda".into());
        let r = one(&f, "storage-data");
        assert_eq!(r.status, Status::Warn);
        assert!(r.detail.contains("USB"), "{r:?}");
        assert!(r.fix.unwrap().contains("migrate-storage --data-dir"));

        // The archive drive unplugged: warn, mount + chattr hint.
        f.storage[2] = crate::doctor::StorageFacts {
            path: "/srv/labstore/archive".into(),
            mount: Some("/srv/labstore".into()),
            mounted: Some(false),
            free_bytes: None,
            ..loc("archive", "")
        };
        let r = one(&f, "storage-archive");
        assert_eq!(r.status, Status::Warn);
        assert!(r.detail.contains("isn't mounted"), "{r:?}");
        let fix = r.fix.unwrap();
        assert!(
            fix.contains("sudo mount /srv/labstore") && fix.contains("chattr +i"),
            "{fix}"
        );

        // Not writable by labd: fail with a chown.
        f.storage[1].writable = Some(false);
        let r = one(&f, "storage-library");
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.fix
                .unwrap()
                .contains("chown labd:labd /srv/data/images/iso")
        );

        // Default library folder not created yet: fine. Configured one missing: warn.
        f.storage[1] = crate::doctor::StorageFacts {
            exists: false,
            default_location: true,
            ..loc("library", "/srv/data/images/iso")
        };
        assert_eq!(one(&f, "storage-library").status, Status::Pass);
        f.storage[1].default_location = false;
        assert_eq!(one(&f, "storage-library").status, Status::Warn);
        // Nearly full archive: warn.
        f.storage[2] = crate::doctor::StorageFacts {
            free_bytes: Some(5 * GIB),
            ..loc("archive", "/x")
        };
        assert_eq!(one(&f, "storage-archive").status, Status::Warn);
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
    fn disk_thresholds() {
        assert_eq!(disk_status(19 * GIB), Status::Fail);
        assert_eq!(disk_status(20 * GIB), Status::Warn);
        assert_eq!(disk_status(99 * GIB + GIB / 2), Status::Warn);
        assert_eq!(disk_status(100 * GIB), Status::Pass);
        let mut f = healthy();
        f.disk = Ok(DiskFacts {
            free_bytes: 50 * GIB,
            ..f.disk.clone().unwrap()
        });
        let r = one(&f, "disk-space");
        assert_eq!(r.status, Status::Warn);
        assert!(
            r.detail.starts_with("50.0 GiB free of 1000.0 GiB"),
            "{}",
            r.detail
        );
        // Missing data dir: measured on the parent, warn with a create command.
        f.disk = Ok(DiskFacts {
            exists: false,
            probed: "/srv".into(),
            free_bytes: 500 * GIB,
            ..f.disk.clone().unwrap()
        });
        let r = one(&f, "disk-space");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(r.fix.as_deref(), Some("sudo install -d -o alice /srv/data"));
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(fmt_bytes(155 * GIB + GIB / 2), "155.5 GiB");
        assert_eq!(fmt_bytes(2048 * GIB), "2.0 TiB");
        assert_eq!(fmt_bytes(512 << 20), "512 MiB");
    }

    #[test]
    fn memory_thresholds() {
        let m = |t, a| parse::MemInfo {
            total_kib: t,
            available_kib: a,
        };
        assert_eq!(memory_status(m(64 << 20, 40 << 20)), Status::Pass);
        assert_eq!(memory_status(m(16 << 20, 12 << 20)), Status::Warn);
        assert_eq!(memory_status(m(64 << 20, 4 << 20)), Status::Warn);
        let mut f = healthy();
        f.ksm_run = Some("0\n".into());
        let r = one(&f, "memory");
        assert_eq!(r.status, Status::Pass);
        assert!(
            r.detail.contains("64.0 GiB total, 48.0 GiB available"),
            "{}",
            r.detail
        );
        assert!(r.detail.contains("ksm/run"));
    }

    #[test]
    fn libvirt_errors_are_classified() {
        let mut f = healthy();
        f.virsh_version = Cmd::err(
            1,
            "error: failed to connect to the hypervisor\nerror: Failed to connect socket to '/var/run/libvirt/libvirt-sock': No such file or directory",
        );
        let r = one(&f, "libvirt");
        assert_eq!(r.status, Status::Fail);
        assert_eq!(
            r.fix.as_deref(),
            Some("sudo systemctl enable --now libvirtd.service")
        );
        f.virsh_version = Cmd::err(
            1,
            "error: authentication unavailable: no polkit agent available to authenticate action 'org.libvirt.unix.manage'",
        );
        let r = one(&f, "libvirt");
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("usermod -aG libvirt alice")
        );
        // The network check is skipped (warn), not failed twice.
        f.virsh_net_info = Cmd::err(1, "error: failed to connect to the hypervisor");
        assert_eq!(one(&f, "libvirt-network").status, Status::Warn);
    }

    #[test]
    fn libvirt_group_states() {
        let mut f = healthy();
        // In /etc/group but the session predates it.
        f.process_gids = vec![1000];
        let r = one(&f, "libvirt-group");
        assert_eq!(r.status, Status::Warn);
        assert!(r.fix.as_deref().unwrap().contains("newgrp libvirt"));
        // Not a member, libvirt still reachable (e.g. other polkit rule) → warn.
        f.etc_group = Some("libvirt:x:956:bob\n".into());
        assert_eq!(one(&f, "libvirt-group").status, Status::Warn);
        // Not a member and libvirt unreachable → fail.
        f.virsh_version = Cmd::err(1, "authentication unavailable");
        assert_eq!(one(&f, "libvirt-group").status, Status::Fail);
        // sudo: judge SUDO_USER by /etc/group only.
        let mut f = healthy();
        f.uid = 0;
        f.via_sudo = true;
        f.process_gids = vec![0];
        assert_eq!(one(&f, "libvirt-group").status, Status::Pass);
    }

    #[test]
    fn network_states() {
        let mut f = healthy();
        f.virsh_net_info = Cmd::ok("Name: default\nActive: no\nAutostart: no\n");
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("net-start default"));
        assert!(r.fix.as_deref().unwrap().contains("net-autostart default"));
        f.virsh_net_info = Cmd::ok("Name: default\nActive: yes\nAutostart: no\n");
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(
            r.fix.as_deref(),
            Some("sudo virsh -c qemu:///system net-autostart default")
        );
        f.virsh_net_info = Cmd::err(
            1,
            "error: failed to get network 'default'\nerror: Network not found: no network with matching name 'default'",
        );
        let r = one(&f, "libvirt-network");
        assert_eq!(r.status, Status::Fail);
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .starts_with("sudo pacman -S libvirt")
        );
        f.distro = Distro::Debian;
        let r = one(&f, "libvirt-network");
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("net-define /usr/share/libvirt/networks/default.xml")
        );
    }

    #[test]
    fn swtpm_missing_libs() {
        let mut f = healthy();
        f.swtpm_ldd = Cmd::ok("\tlibcrypto.so.4 => not found\n\tlibc.so.6 => /usr/lib/libc.so.6\n");
        let r = one(&f, "swtpm");
        assert_eq!(r.status, Status::Fail);
        assert!(r.detail.contains("libcrypto.so.4"));
        assert!(r.fix.as_deref().unwrap().starts_with("sudo pacman -Syu"));
        let mut f = healthy();
        f.swtpm_setup = None;
        assert_eq!(one(&f, "swtpm").status, Status::Fail);
    }

    #[test]
    fn firmware() {
        assert!(is_secure_boot_firmware(Path::new(
            "/usr/share/OVMF/OVMF_CODE_4M.ms.fd"
        )));
        assert!(is_secure_boot_firmware(Path::new(
            "/usr/share/edk2/ovmf/OVMF_CODE_4M.secboot.qcow2"
        )));
        assert!(!is_secure_boot_firmware(Path::new(
            "/usr/share/OVMF/OVMF_CODE_4M.fd"
        )));
        let mut f = healthy();
        f.firmware = vec![PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd")];
        assert_eq!(one(&f, "uefi-firmware").status, Status::Warn);
        f.firmware.clear();
        assert_eq!(one(&f, "uefi-firmware").status, Status::Fail);
    }

    #[test]
    fn secure_boot_keys_cases() {
        let mut f = healthy();
        let r = one(&f, "secure-boot-keys");
        assert_eq!(r.status, Status::Pass);
        assert!(r.detail.contains("OVMF_VARS_4M.ms.fd"), "{}", r.detail);
        f.secure_boot_vars = SecureBootVars::Testlab {
            template: "/usr/share/edk2/x64/OVMF_VARS.4m.fd".into(),
            made: None,
        };
        let r = one(&f, "secure-boot-keys");
        assert_eq!(r.status, Status::Pass);
        assert!(r.detail.contains("when it starts"), "{}", r.detail);
        f.secure_boot_vars = SecureBootVars::Testlab {
            template: "/usr/share/edk2/x64/OVMF_VARS.4m.fd".into(),
            made: Some("/data/firmware/OVMF_VARS.testlab-ms-v1.abc.fd".into()),
        };
        let r = one(&f, "secure-boot-keys");
        assert!(r.detail.contains("/data/firmware/"), "{}", r.detail);
        assert!(r.detail.contains("setup mode"), "{}", r.detail);
        f.secure_boot_vars = SecureBootVars::Missing;
        let r = one(&f, "secure-boot-keys");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(r.fix.as_deref(), Some("sudo pacman -S --needed edk2-ovmf"));
    }

    #[test]
    fn docker_forward_cases() {
        let root = Cmd::err(
            4,
            "iptables v1.8.13 (nf_tables): Could not fetch rule set generation id: Permission denied (you must be root)",
        );
        // Not root, hook installed → pass (unverified).
        let mut f = healthy();
        f.iptables_docker_user = root.clone();
        f.iptables_forward = root.clone();
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Pass);
        assert!(r.detail.contains("sudo labctl doctor"));
        // Not root, no hook → warn: rerun with sudo.
        f.libvirt_hook = None;
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(
            r.fix.as_deref(),
            Some("Run `sudo labctl doctor` for this check")
        );
        // Root, no hook, no rules, FORWARD DROP → fail.
        f.iptables_docker_user = Cmd::ok("-N DOCKER-USER\n-A DOCKER-USER -j RETURN\n");
        f.iptables_forward = Cmd::ok("-P FORWARD DROP\n");
        let r = one(&f, "docker-forward");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("-i virbr0 -j ACCEPT"));
        // Root, hook present but rules not loaded → warn.
        f.libvirt_hook = healthy().libvirt_hook;
        assert_eq!(one(&f, "docker-forward").status, Status::Warn);
        // FORWARD ACCEPT → nothing blocks.
        f.iptables_forward = Cmd::ok("-P FORWARD ACCEPT\n");
        assert_eq!(one(&f, "docker-forward").status, Status::Pass);
        // No docker at all → pass.
        let mut f = healthy();
        f.docker_bin = None;
        f.libvirt_hook = None;
        assert_eq!(one(&f, "docker-forward").status, Status::Pass);
    }

    #[test]
    fn iommu_fix_depends_on_bootloader() {
        let mut f = healthy();
        f.iommu_active = false;
        let r = one(&f, "iommu");
        assert_eq!(r.status, Status::Warn);
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("intel_iommu=on iommu=pt")
        );
        assert!(r.fix.as_deref().unwrap().contains("/boot/loader/entries/"));
        f.bootloader = Bootloader::Grub;
        assert!(one(&f, "iommu").fix.unwrap().contains("grub-mkconfig"));
    }

    #[test]
    fn nvidia_cases() {
        let mut f = healthy();
        f.nvidia_smi = Cmd::Exited {
            code: Some(18),
            stdout: "Failed to initialize NVML: Driver/library version mismatch\n".into(),
            stderr: String::new(),
        };
        let r = one(&f, "nvidia-gpu");
        assert_eq!(r.status, Status::Warn);
        assert_eq!(r.fix.as_deref(), Some("Reboot the host"));
        f.nvidia_smi = Cmd::NotFound;
        f.nvidia_ctk = None;
        let rs = evaluate(&f);
        assert_eq!(get(&rs, "nvidia-gpu").status, Status::Warn);
        assert!(
            get(&rs, "nvidia-container-toolkit")
                .detail
                .starts_with("Skipped")
        );
        // Driver present, toolkit absent, but Docker has the nvidia runtime → pass.
        let mut f = healthy();
        f.nvidia_ctk = None;
        f.docker_info = Cmd::ok("29.0.0|nvidia,runc,\n");
        let r = one(&f, "nvidia-container-toolkit");
        assert_eq!(r.status, Status::Pass);
        assert!(r.detail.contains("nvidia runtime"));
        f.docker_info = Cmd::ok("29.0.0|runc,\n");
        let r = one(&f, "nvidia-container-toolkit");
        assert_eq!(r.status, Status::Warn);
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("nvidia-ctk runtime configure")
        );
    }

    #[test]
    fn tailscale_cases() {
        let mut f = healthy();
        f.tailscale_status = Cmd::Exited {
            code: Some(1),
            stdout: r#"{"BackendState":"NeedsLogin","TailscaleIPs":null,"Self":null}"#.into(),
            stderr: String::new(),
        };
        let r = one(&f, "tailscale");
        assert_eq!(r.status, Status::Fail);
        assert_eq!(r.fix.as_deref(), Some("sudo tailscale up"));
        f.tailscale_status = Cmd::err(
            1,
            "failed to connect to local tailscaled; it doesn't appear to be running",
        );
        assert_eq!(
            one(&f, "tailscale").fix.as_deref(),
            Some("sudo systemctl enable --now tailscaled")
        );
        let mut f = healthy();
        f.tailscale_socket_present = false;
        assert_eq!(one(&f, "tailscale").status, Status::Warn);
    }

    #[test]
    fn docker_cases() {
        let mut f = healthy();
        f.docker_info = Cmd::err(
            1,
            "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock",
        );
        let r = one(&f, "docker");
        assert_eq!(r.status, Status::Warn);
        assert!(
            r.fix
                .as_deref()
                .unwrap()
                .contains("usermod -aG docker alice")
        );
        f.docker_info = Cmd::err(
            1,
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
        );
        assert_eq!(
            one(&f, "docker").fix.as_deref(),
            Some("sudo systemctl enable --now docker")
        );
    }

    #[test]
    fn labd_cases() {
        let mut f = healthy();
        assert_eq!(
            one(&f, "labd").detail,
            "labd 0.1.0 is running at http://127.0.0.1:7610."
        );
        f.labd = LabdProbe::Http {
            status: 404,
            body: "nope".into(),
        };
        assert_eq!(one(&f, "labd").status, Status::Warn);
        f.labd = LabdProbe::Unreachable("connection refused".into());
        let r = one(&f, "labd");
        assert_eq!(r.status, Status::Warn);
        assert!(r.fix.as_deref().unwrap().contains("systemctl start labd"));
    }

    #[test]
    fn cpu_virt_missing_fails_with_vendor_specific_fix() {
        let mut f = healthy();
        f.cpuinfo = Some("vendor_id : GenuineIntel\nflags : fpu sse\n".into());
        let r = one(&f, "cpu-virtualization");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("VT-x"));
    }
}
