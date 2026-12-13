//! macOS Apple Silicon Tart worker preflight checks (Apple Silicon arch, `tart`, APFS,
//! `pmset` sleep configuration, host memory).

use std::path::{Path, PathBuf};

use lab_core::doctor::CheckResult;

use super::{Cmd, fail, fmt_bytes, pass, probe_statvfs_bytes, run_cmd, warn};

const DISK_FAIL_BYTES: u64 = 40 << 30;
const DISK_WARN_BYTES: u64 = 100 << 30;
const RAM_WARN_BYTES: u64 = 16 << 30;

/// Pure host facts collected for macOS Tart node checks.
#[derive(Debug, Clone)]
pub struct MacOsFacts {
    pub os: String,
    pub arch: String,
    pub tart_bin: Option<PathBuf>,
    pub tart_version: Cmd,
    pub disk_path: PathBuf,
    pub disk: Result<(u64, u64), String>,
    pub fstype: Option<String>,
    pub pmset: Cmd,
    pub memsize_bytes: Option<u64>,
    pub remote_update_path: Result<PathBuf, String>,
}

/// Collect live macOS host facts asynchronously.
pub async fn probe(data_dir: &Path) -> MacOsFacts {
    let tart_bin = which::which("tart").ok().or_else(|| {
        let hb = PathBuf::from("/opt/homebrew/bin/tart");
        hb.exists().then_some(hb)
    });

    let tart_home = std::env::var_os("TART_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".tart")))
        .unwrap_or_else(|| data_dir.to_path_buf());

    let (tart_version, pmset, mem_cmd, diskutil_cmd) = tokio::join!(
        async {
            match &tart_bin {
                Some(p) => run_cmd(&p.to_string_lossy(), &["--version"]).await,
                None => Cmd::NotFound,
            }
        },
        run_cmd("pmset", &["-g"]),
        run_cmd("sysctl", &["-n", "hw.memsize"]),
        run_cmd("diskutil", &["info", "/"]),
    );

    let disk = probe_statvfs_bytes(&tart_home).map(|(total, free, _)| (total, free));
    let fstype = diskutil_cmd.success().and_then(parse_diskutil_fstype);
    let memsize_bytes = mem_cmd.success().and_then(|s| s.trim().parse::<u64>().ok());
    let remote_update_path = match std::env::current_exe() {
        Ok(exe) => crate::service::is_macos_path_remote_updatable(&exe).map(|()| exe),
        Err(e) => Err(format!("couldn't determine current lab-node path: {e}")),
    };

    MacOsFacts {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        tart_bin,
        tart_version,
        disk_path: tart_home,
        disk,
        fstype,
        pmset,
        memsize_bytes,
        remote_update_path,
    }
}

/// Parse filesystem personality from `diskutil info /` output (e.g. `"APFS"`).
pub fn parse_diskutil_fstype(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        let key = k.trim();
        (key.eq_ignore_ascii_case("Type (Bundle)")
            || key.eq_ignore_ascii_case("File System Personality"))
        .then(|| v.trim().to_owned())
        .filter(|s| !s.is_empty())
    })
}

/// Parse `sleep` setting from `pmset -g` output.
pub fn parse_pmset_sleep(output: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let key = parts.next()?;
        (key == "sleep").then(|| parts.next()?.parse::<u32>().ok())?
    })
}

/// Evaluate all macOS Tart worker checks purely from `facts`.
pub fn evaluate(f: &MacOsFacts) -> Vec<CheckResult> {
    vec![
        check_apple_silicon(f),
        check_tart(f),
        check_apfs(f),
        check_pmset(f),
        check_memory(f),
        check_remote_update(f),
    ]
}

fn check_apple_silicon(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "apple-silicon";
    const T: &str = "Apple Silicon";
    if f.os == "macos" && f.arch == "aarch64" {
        pass(ID, T, "Running on Apple Silicon macOS (aarch64).")
    } else {
        fail(
            ID,
            T,
            format!(
                "Detected {}/{}; Tart macOS VMs require Apple Silicon macOS (macos/aarch64).",
                f.os, f.arch
            ),
            "Run macOS Tart worker nodes on an Apple Silicon Mac (M1/M2/M3/M4).",
        )
    }
}

fn check_tart(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "tart";
    const T: &str = "Tart CLI";
    let Some(path) = &f.tart_bin else {
        return fail(
            ID,
            T,
            "tart is not installed.",
            "brew install cirruslabs/cli/tart",
        );
    };
    if let Some(ver) = f.tart_version.success() {
        pass(
            ID,
            T,
            format!("tart {} ready at {}.", ver.trim(), path.display()),
        )
    } else {
        fail(
            ID,
            T,
            format!(
                "tart at {} failed: {}",
                path.display(),
                f.tart_version.first_error_line()
            ),
            "brew reinstall cirruslabs/cli/tart",
        )
    }
}

fn check_apfs(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "apfs";
    const T: &str = "APFS & disk space";
    let is_apfs = f
        .fstype
        .as_deref()
        .is_some_and(|s| s.to_ascii_lowercase().contains("apfs"));
    if let Some(fs) = &f.fstype
        && !is_apfs
    {
        return fail(
            ID,
            T,
            format!(
                "{} is on {fs}, not APFS (required for instant copy-on-write Tart clones).",
                f.disk_path.display()
            ),
            "Move TART_HOME onto an APFS volume.",
        );
    }
    let (total, free) = match &f.disk {
        Ok(pair) => *pair,
        Err(e) => {
            return fail(
                ID,
                T,
                format!(
                    "Couldn't check free space on {}: {e}.",
                    f.disk_path.display()
                ),
                "Check that TART_HOME is accessible.",
            );
        }
    };
    let fs_label = f.fstype.as_deref().unwrap_or("APFS");
    let detail = format!(
        "{fs_label} at {}: {} free of {}.",
        f.disk_path.display(),
        fmt_bytes(free),
        fmt_bytes(total)
    );
    if free < DISK_FAIL_BYTES {
        fail(
            ID,
            T,
            format!("{detail} Under 40 GiB free (macOS VMs need ~50+ GiB)."),
            "Free space or prune unused Tart images (`tart list` / `tart delete`).",
        )
    } else if free < DISK_WARN_BYTES {
        warn(
            ID,
            T,
            format!("{detail} Under 100 GiB free."),
            "Free disk space to fit multiple macOS VMs and OCI base images.",
        )
    } else {
        pass(ID, T, detail)
    }
}

fn check_pmset(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "pmset";
    const T: &str = "Sleep settings (pmset)";
    let Some(out) = f.pmset.success() else {
        return warn(
            ID,
            T,
            format!(
                "Couldn't inspect `pmset -g`: {}.",
                f.pmset.first_error_line()
            ),
            "sudo pmset -c sleep 0 disablesleep 0",
        );
    };
    match parse_pmset_sleep(out) {
        Some(0) => pass(
            ID,
            T,
            "System sleep is disabled (sleep 0), so running VMs stay online.",
        ),
        Some(mins) => warn(
            ID,
            T,
            format!(
                "System sleep is set to {mins} minute(s); sleeping drops active VMs and WebSocket sessions."
            ),
            "sudo pmset -c sleep 0",
        ),
        None => warn(
            ID,
            T,
            "Couldn't find `sleep` setting in `pmset -g` output.",
            "Verify `pmset -g` shows `sleep 0` on AC power (`sudo pmset -c sleep 0`).",
        ),
    }
}

fn check_memory(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "memory";
    const T: &str = "Host memory";
    let Some(bytes) = f.memsize_bytes else {
        return warn(
            ID,
            T,
            "Couldn't read hw.memsize.",
            "Run `sysctl -n hw.memsize` to verify RAM.",
        );
    };
    if bytes < RAM_WARN_BYTES {
        warn(
            ID,
            T,
            format!(
                "{} unified memory (under 16 GiB limits macOS VM sizing).",
                fmt_bytes(bytes)
            ),
            "Keep max_vms = 1 and allocate 8 GiB or less per macOS VM.",
        )
    } else {
        pass(
            ID,
            T,
            format!("{} unified memory available.", fmt_bytes(bytes)),
        )
    }
}

fn check_remote_update(f: &MacOsFacts) -> CheckResult {
    const ID: &str = "remote-update";
    const T: &str = "Remote node updates";
    match &f.remote_update_path {
        Ok(path) => pass(
            ID,
            T,
            format!(
                "{} is in a user-writable non-Homebrew directory; remote binary updates are enabled.",
                path.display()
            ),
        ),
        Err(reason) => warn(
            ID,
            T,
            format!("Remote updates are unavailable: {reason}."),
            "Install into ~/.local/share/lab-node/bin via deploy/install-node.sh and run `lab-node service install`.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use lab_core::doctor::Status;

    use super::*;

    fn healthy_mac() -> MacOsFacts {
        MacOsFacts {
            os: "macos".into(),
            arch: "aarch64".into(),
            tart_bin: Some(PathBuf::from("/opt/homebrew/bin/tart")),
            tart_version: Cmd::ok("2.24.0\n"),
            disk_path: PathBuf::from("/Users/lab/.tart"),
            disk: Ok((1000 << 30, 450 << 30)),
            fstype: Some("APFS".into()),
            pmset: Cmd::ok(
                "System-wide power settings:\n sleep                0\n displaysleep         10\n",
            ),
            memsize_bytes: Some(48 << 30),
            remote_update_path: Ok(PathBuf::from(
                "/Users/lab/.local/share/lab-node/bin/lab-node",
            )),
        }
    }

    #[test]
    fn healthy_macos_tart_node_passes_all_checks() {
        let results = evaluate(&healthy_mac());
        assert_eq!(
            lab_core::doctor::report::exit_code(&results),
            0,
            "{results:#?}"
        );
        assert!(results.iter().any(|r| r.id == "apple-silicon"));
        assert!(results.iter().any(|r| r.id == "tart"));
        assert!(results.iter().any(|r| r.id == "apfs"));
        assert!(results.iter().any(|r| r.id == "pmset"));
    }

    #[test]
    fn flags_intel_mac_missing_tart_and_enabled_sleep() {
        let mut f = healthy_mac();
        f.arch = "x86_64".into();
        f.tart_bin = None;
        f.pmset = Cmd::ok(" sleep 15\n");

        let results = evaluate(&f);
        assert_eq!(lab_core::doctor::report::exit_code(&results), 2);
        assert_eq!(
            results
                .iter()
                .find(|r| r.id == "apple-silicon")
                .unwrap()
                .status,
            Status::Fail
        );
        assert_eq!(
            results.iter().find(|r| r.id == "tart").unwrap().status,
            Status::Fail
        );
        assert_eq!(
            results.iter().find(|r| r.id == "pmset").unwrap().status,
            Status::Warn
        );
    }

    #[test]
    fn parses_diskutil_and_pmset_outputs() {
        assert_eq!(
            parse_diskutil_fstype("   File System Personality:   APFS\n"),
            Some("APFS".into())
        );
        assert_eq!(parse_pmset_sleep(" sleep   0\n"), Some(0));
        assert_eq!(
            parse_pmset_sleep(" sleep   30 (sleep prevented by ...)\n"),
            Some(30)
        );
    }

    #[test]
    fn homebrew_or_non_writable_path_warns_on_remote_update() {
        let mut f = healthy_mac();
        f.remote_update_path = Err("/opt/homebrew/bin/lab-node is managed by Homebrew".into());
        let results = evaluate(&f);
        assert_eq!(lab_core::doctor::report::exit_code(&results), 1);
        let check = results.iter().find(|r| r.id == "remote-update").unwrap();
        assert_eq!(check.status, Status::Warn);
        assert!(check.detail.contains("Homebrew"), "{}", check.detail);
    }
}
