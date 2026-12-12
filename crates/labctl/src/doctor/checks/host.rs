//! Controller host services and hardware checks: Docker daemon, controller RAM, `labd` daemon
//! health, and compute-node hypervisor reminder.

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

/// Classify controller host RAM: under 2 GiB total or under 512 MiB available warns; never fails.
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
        return pass(
            ID,
            T,
            "Skipped /proc/meminfo check (not available on this OS; informational only).",
        );
    };
    let kib = |k: u64| fmt_bytes(k.saturating_mul(1024));
    let base = format!(
        "{} total, {} available.",
        kib(m.total_kib),
        kib(m.available_kib)
    );
    match memory_status(m) {
        Status::Pass => pass(ID, T, base),
        _ if m.total_kib < RAM_WARN_TOTAL_KIB => warn(
            ID,
            T,
            format!("{base} Under 2 GiB is tight for labd, PostgreSQL, and guacd."),
            "Provision at least 2 GiB RAM on the controller host (compute RAM lives on lab-node workers)",
        ),
        _ => warn(
            ID,
            T,
            format!("{base} Under 512 MiB is currently available on the controller host."),
            "Free memory or stop unused services on the controller host",
        ),
    }
}

pub fn labd(f: &Facts) -> CheckResult {
    const ID: &str = "labd";
    const T: &str = "labd (portal daemon)";
    let url = &f.labd_url;
    match &f.labd {
        LabdProbe::Http { status: 200, body }
            if let Some(h) = parse::labd_health(body)
                && h.status == "ok" =>
        {
            if h.version.is_empty() {
                pass(ID, T, format!("labd is running at {url}."))
            } else {
                pass(ID, T, format!("labd {} is running at {url}.", h.version))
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

/// Informational note reminding operators that hypervisor checks run on compute workers.
pub fn compute_nodes() -> CheckResult {
    pass(
        "compute-nodes",
        "Compute nodes (hypervisors)",
        "Hypervisors run on compute workers, not the controller. Run `lab-node doctor` on each Linux KVM or macOS Tart worker host.",
    )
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
        assert_eq!(memory_status(m(4 << 20, 2 << 20)), Status::Pass);
        assert_eq!(memory_status(m(1 << 20, 768 << 10)), Status::Warn);
        assert_eq!(memory_status(m(8 << 20, 256 << 10)), Status::Warn);
        let f = healthy();
        let r = one(&f, "memory");
        assert_eq!(r.status, Status::Pass);
        assert!(
            r.detail.contains("8.0 GiB total, 6.0 GiB available"),
            "{}",
            r.detail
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
