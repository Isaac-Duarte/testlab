//! Virtualization readiness checks: CPU extensions, KVM, libvirt, TPM, UEFI/Secure Boot,
//! required VM tooling, and IOMMU.

use std::path::Path;

use super::{fail, install, pass, relogin, warn};
use crate::doctor::parse::{self, CpuVendor, Distro};
use crate::doctor::{Bootloader, CheckResult, Cmd, DevAccess, Facts, SecureBootVars};

/// Does this firmware file support Secure Boot (needed by Windows 11)?
pub fn is_secure_boot_firmware(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.contains("secboot") || name.contains(".ms.")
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

/// Check whether new Windows VMs receive Secure Boot NVRAM templates with Microsoft's keys.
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

pub(super) fn tool(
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::doctor::Status;
    use crate::doctor::checks::tests::{healthy, one};

    #[test]
    fn cpu_virt_missing_fails_with_vendor_specific_fix() {
        let mut f = healthy();
        f.cpuinfo = Some("vendor_id : GenuineIntel\nflags : fpu sse\n".into());
        let r = one(&f, "cpu-virtualization");
        assert_eq!(r.status, Status::Fail);
        assert!(r.fix.as_deref().unwrap().contains("VT-x"));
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
}
