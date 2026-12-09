//! Host services and hardware checks: NVIDIA GPU and container toolkit, Docker daemon,
//! system memory and KSM, and `labd` daemon health.

use super::{RAM_WARN_AVAILABLE_KIB, RAM_WARN_TOTAL_KIB, fmt_bytes, install, pass, relogin, warn};
use crate::doctor::parse::{self, Distro};
use crate::doctor::{CheckResult, Cmd, Facts, LabdProbe, Status};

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

/// Classify host RAM: under 32 GiB total or under 8 GiB available warns; never fails.
pub fn memory_status(m: parse::MemInfo) -> Status {
    if m.total_kib < RAM_WARN_TOTAL_KIB || m.available_kib < RAM_WARN_AVAILABLE_KIB {
        Status::Warn
    } else {
        Status::Pass
    }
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
    use super::*;
    use crate::doctor::checks::evaluate;
    use crate::doctor::checks::tests::{get, healthy, one};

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
}
