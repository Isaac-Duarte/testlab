//! Host services and hardware checks: Docker daemon, system memory and KSM, and `labd`
//! daemon health.

use super::{RAM_WARN_AVAILABLE_KIB, RAM_WARN_TOTAL_KIB, fmt_bytes, install, pass, relogin, warn};
use crate::doctor::parse;
use crate::doctor::{CheckResult, Cmd, Facts, LabdProbe, Status};

pub fn docker(f: &Facts) -> CheckResult {
    const ID: &str = "docker";
    const T: &str = "Docker";
    let start = "sudo systemctl enable --now docker";
    if f.docker_bin.is_none() {
        return warn(
            ID,
            T,
            "Docker isn't installed. Testlab needs it for browser consoles (guacd).",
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
            if v.is_empty() {
                pass(ID, T, format!("labd is running at {url}."))
            } else {
                pass(ID, T, format!("labd {v} is running at {url}."))
            }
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
    use crate::doctor::checks::tests::{healthy, one};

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
