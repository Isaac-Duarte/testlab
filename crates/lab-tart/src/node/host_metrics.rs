//! macOS host and per-VM performance metric samplers for `lab-tart`.
//!
//! All text parsers in this module are pure `&str` functions so they run and are tested
//! deterministically on Linux CI without macOS-specific syscalls. Live sampling uses
//! [`lab_node_proto::process::run_bounded_command`] with strict timeouts and stdout/stderr caps.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Timeout for short-lived macOS host metric commands (`sysctl`, `top`, `memory_pressure`, `ps`).
const PERF_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum stdout/stderr capture size for host metric commands (64 `KiB`).
const PERF_CMD_MAX_BYTES: usize = 64 * 1024;

/// Maximum stdout capture size for `ps -axo pid,pcpu,rss,args` (256 `KiB`).
const PS_CMD_MAX_BYTES: usize = 256 * 1024;

/// Fixed block size reported by POSIX `stat.st_blocks` (bytes).
#[cfg(unix)]
const STAT_BLOCK_BYTES: u64 = 512;

/// Flags accepted by `tart run` that consume the immediately following argument token when passed
/// without `=`.
const TART_RUN_VALUE_FLAGS: &[&str] = &[
    "--dir",
    "--disk",
    "--disk-opts",
    "--display",
    "--net-bridged",
    "--net-softnet-allow",
    "--net-softnet-expose",
    "--root-disk-opts",
    "--serial-path",
    "--vnc-experimental-port",
];

/// Point-in-time macOS host performance sample for capacity telemetry and node health.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MacHostPerfSample {
    /// Aggregate host CPU utilization percentage (`0.0..=100.0`) from `top -l 1 -n 0`.
    pub cpu_usage_pct: Option<f32>,
    /// 1-minute load average from `sysctl -n vm.loadavg`.
    pub load_avg_1m: Option<f32>,
    /// 5-minute load average from `sysctl -n vm.loadavg`.
    pub load_avg_5m: Option<f32>,
    /// 15-minute load average from `sysctl -n vm.loadavg`.
    pub load_avg_15m: Option<f32>,
    /// Total swap space in MiB from `sysctl -n vm.swapusage`.
    pub swap_total_mib: Option<u64>,
    /// Used swap space in MiB from `sysctl -n vm.swapusage`.
    pub swap_used_mib: Option<u64>,
    /// Memory pressure percentage (`0.0..=100.0`, derived as `100 - free_pct`) from
    /// `memory_pressure -Q`.
    pub mem_pressure_pct: Option<f32>,
    /// Sum of cached file sizes in bytes under `<tart_home>/cache/`.
    pub cache_used_bytes: u64,
}

/// Integrates instantaneous `ps` `%CPU` readings into monotonic per-VM `cpu_time_ns` counters
/// compatible with [`lab_core::stats::cpu_pct`].
///
/// On macOS, `ps -axo pid,pcpu,rss,args` reports unnormalized CPU percentage across all cores
/// (e.g. `200.0` = 2 full cores busy). Integrating `(pcpu / 100.0) * elapsed_ns` yields the
/// CPU nanoseconds consumed over `elapsed`, so `lab_core::stats::cpu_pct` recovers the
/// normalized `0.0..=100.0` guest utilization accurately.
#[derive(Debug, Default)]
pub struct TartCpuAccumulator {
    inner: Mutex<HashMap<String, (Instant, u64)>>,
}

impl TartCpuAccumulator {
    /// Create an empty [`TartCpuAccumulator`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an instantaneous `pcpu_pct` reading for `vm_name` at monotonic timestamp `now`,
    /// returning the updated cumulative `cpu_time_ns`.
    ///
    /// On the first observation for `vm_name`, initializes the baseline at `0` ns.
    pub fn record_at(&self, vm_name: &str, pcpu_pct: f32, now: Instant) -> u64 {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map.entry(vm_name.to_owned()).or_insert((now, 0));
        let elapsed = now.saturating_duration_since(entry.0);
        if !elapsed.is_zero() && pcpu_pct.is_finite() && pcpu_pct > 0.0 {
            let delta_ns =
                ((f64::from(pcpu_pct) / 100.0) * (elapsed.as_nanos() as f64)).round() as u64;
            entry.1 = entry.1.saturating_add(delta_ns);
        }
        entry.0 = now;
        entry.1
    }

    /// Record an instantaneous `pcpu_pct` reading at `Instant::now()`.
    pub fn record(&self, vm_name: &str, pcpu_pct: f32) -> u64 {
        self.record_at(vm_name, pcpu_pct, Instant::now())
    }

    /// Drop accumulated baselines for any VM no longer in `running_vms` so restarted VMs start
    /// from a fresh `0` baseline.
    pub fn retain_running(&self, running_vms: &HashSet<&str>) {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|vm, _| running_vms.contains(vm.as_str()));
    }
}

/// Async macOS host and Tart VM performance sampler backed by bounded BSD utilities.
#[derive(Debug, Clone)]
pub struct MacPerfSampler {
    tart_home: PathBuf,
}

impl MacPerfSampler {
    /// Construct a [`MacPerfSampler`] rooted at `tart_home` (typically `$TART_HOME` or
    /// `$HOME/.tart`).
    pub fn new(tart_home: impl Into<PathBuf>) -> Self {
        Self {
            tart_home: tart_home.into(),
        }
    }

    /// Configured Tart home directory.
    pub fn tart_home(&self) -> &Path {
        &self.tart_home
    }

    /// Sample macOS host CPU, load averages, swap usage, memory pressure, and Tart cache size
    /// concurrently via bounded subprocesses.
    pub async fn sample(&self) -> MacHostPerfSample {
        let tart_home = self.tart_home.clone();
        let (load_out, swap_out, top_out, pressure_out, cache_res) = tokio::join!(
            run_stdout("sysctl", &["-n", "vm.loadavg"], PERF_CMD_MAX_BYTES),
            run_stdout("sysctl", &["-n", "vm.swapusage"], PERF_CMD_MAX_BYTES),
            run_stdout("top", &["-l", "1", "-n", "0"], PERF_CMD_MAX_BYTES),
            run_stdout("memory_pressure", &["-Q"], PERF_CMD_MAX_BYTES),
            tokio::task::spawn_blocking(move || tart_cache_used_bytes(&tart_home)),
        );

        let load = load_out.as_deref().and_then(parse_loadavg);
        let swap = swap_out.as_deref().and_then(parse_swapusage);
        let cpu_usage_pct = top_out.as_deref().and_then(parse_top_cpu_usage);
        let mem_pressure_pct = pressure_out.as_deref().and_then(parse_memory_pressure);
        let cache_used_bytes = cache_res.unwrap_or(0);

        MacHostPerfSample {
            cpu_usage_pct,
            load_avg_1m: load.map(|(m1, _, _)| m1),
            load_avg_5m: load.map(|(_, m5, _)| m5),
            load_avg_15m: load.map(|(_, _, m15)| m15),
            swap_total_mib: swap.map(|(t, _)| t),
            swap_used_mib: swap.map(|(_, u)| u),
            mem_pressure_pct,
            cache_used_bytes,
        }
    }

    /// Sample per-VM `(cpu_pct, rss_mib)` across running Tart VMs via `ps -axo pid,pcpu,rss,args`.
    pub async fn sample_vm_ps_stats(&self) -> HashMap<String, (f32, u64)> {
        let Some(stdout) = run_stdout("ps", &["-axo", "pid,pcpu,rss,args"], PS_CMD_MAX_BYTES).await
        else {
            return HashMap::new();
        };
        parse_tart_ps_stats(&stdout)
    }
}

impl Default for MacPerfSampler {
    fn default() -> Self {
        let tart_home =
            crate::node::config::resolve_tart_home_env().unwrap_or_else(|| PathBuf::from("/"));
        Self::new(tart_home)
    }
}

async fn run_stdout(program: &str, args: &[&str], max_stdout_bytes: usize) -> Option<String> {
    let out = lab_node_proto::process::run_bounded_command(
        program,
        args,
        None,
        max_stdout_bytes,
        PERF_CMD_MAX_BYTES,
        PERF_CMD_TIMEOUT,
    )
    .await
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse `(load_1m, load_5m, load_15m)` from `sysctl -n vm.loadavg` output
/// (e.g. `{ 2.45 1.80 1.62 }`).
pub fn parse_loadavg(stdout: &str) -> Option<(f32, f32, f32)> {
    let cleaned = stdout.trim().trim_start_matches('{').trim_end_matches('}');
    let mut fields = cleaned.split_whitespace();
    let m1 = parse_non_negative_f32(fields.next()?)?;
    let m5 = parse_non_negative_f32(fields.next()?)?;
    let m15 = parse_non_negative_f32(fields.next()?)?;
    Some((m1, m5, m15))
}

/// Parse `(total_mib, used_mib)` from `sysctl -n vm.swapusage` output
/// (e.g. `total = 2048.00M  used = 512.00M  free = 1536.00M  (encrypted)`).
pub fn parse_swapusage(stdout: &str) -> Option<(u64, u64)> {
    let mut total_mib = None;
    let mut used_mib = None;

    let tokens: Vec<&str> = stdout.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let key = tokens[i].trim_end_matches('=');
        let value_tok = if let Some((_, rhs)) = tokens[i].split_once('=') {
            if rhs.is_empty() {
                tokens.get(i + 1).copied()
            } else {
                Some(rhs)
            }
        } else if tokens.get(i + 1).copied() == Some("=") {
            i += 1;
            tokens.get(i + 1).copied()
        } else {
            None
        };

        if let Some(raw) = value_tok {
            match key {
                "total" => total_mib = parse_size_mib(raw),
                "used" => used_mib = parse_size_mib(raw),
                _ => {}
            }
        }
        i += 1;
    }

    Some((total_mib?, used_mib?))
}

/// Parse host CPU utilization percentage (`0.0..=100.0`) from `top -l 1 -n 0` output
/// (e.g. `CPU usage: 12.34% user, 5.67% sys, 81.99% idle` -> `18.01`).
pub fn parse_top_cpu_usage(stdout: &str) -> Option<f32> {
    let rest = stdout.lines().find_map(|line| {
        let trimmed = line.trim();
        trimmed.strip_prefix("CPU usage:")
    })?;

    let mut user: Option<f32> = None;
    let mut sys: Option<f32> = None;
    let mut idle: Option<f32> = None;

    for part in rest.split(',') {
        let mut tokens = part.split_whitespace();
        let Some(pct_tok) = tokens.next() else {
            continue;
        };
        let Some(label) = tokens.next() else {
            continue;
        };
        let Some(pct) = pct_tok.strip_suffix('%').and_then(parse_non_negative_f32) else {
            continue;
        };
        match label {
            "user" => user = Some(pct),
            "sys" => sys = Some(pct),
            "idle" => idle = Some(pct),
            _ => {}
        }
    }

    if let (Some(u), Some(s)) = (user, sys) {
        return Some((u + s).clamp(0.0, 100.0));
    }
    idle.map(|id| (100.0 - id).clamp(0.0, 100.0))
}

/// Parse host memory pressure percentage (`0.0..=100.0`) from `memory_pressure -Q` output
/// (e.g. `System-wide memory free percentage: 64%` -> `36.0`).
pub fn parse_memory_pressure(stdout: &str) -> Option<f32> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("System-wide memory free percentage:") else {
            continue;
        };
        let raw = rest.trim().trim_end_matches('%').trim();
        let free_pct = parse_non_negative_f32(raw)?;
        if free_pct > 100.0 {
            return None;
        }
        return Some((100.0 - free_pct).clamp(0.0, 100.0));
    }
    None
}

/// Parse `ps -axo pid,pcpu,rss,args` output into per-VM `(cpu_pct, rss_mib)` stats for running
/// Tart VMs.
///
/// Matches `tart run [flags...] <vm_name>` processes as well as `Virtualization.framework`
/// helper processes (`com.apple.Virtualization.VirtualMachine`). When a Virtualization helper
/// process includes `/vms/<vm_name>` in its arguments it is attributed to `<vm_name>`; when it
/// carries no VM path (standard macOS XPC launchd behavior) and exactly one `tart run` process is
/// active, its CPU and RSS are folded into that single running VM.
pub fn parse_tart_ps_stats(stdout: &str) -> HashMap<String, (f32, u64)> {
    // Accumulate `(cpu_pct, rss_kib)` per VM before converting KiB -> MiB.
    let mut accum: HashMap<String, (f32, u64)> = HashMap::new();
    let mut unattributed_vz: Vec<(f32, u64)> = Vec::new();

    for line in stdout.lines() {
        let Some((pcpu, rss_kib, args)) = parse_ps_line(line) else {
            continue;
        };

        if let Some(vm_name) = extract_tart_run_vm(args) {
            let entry = accum.entry(vm_name).or_insert((0.0, 0));
            entry.0 += pcpu;
            entry.1 = entry.1.saturating_add(rss_kib);
        } else if is_virtualization_helper(args) {
            if let Some(vm_name) = extract_vm_name_from_path(args) {
                let entry = accum.entry(vm_name).or_insert((0.0, 0));
                entry.0 += pcpu;
                entry.1 = entry.1.saturating_add(rss_kib);
            } else {
                unattributed_vz.push((pcpu, rss_kib));
            }
        }
    }

    if accum.len() == 1
        && !unattributed_vz.is_empty()
        && let Some(entry) = accum.values_mut().next()
    {
        for (cpu, rss_kib) in unattributed_vz {
            entry.0 += cpu;
            entry.1 = entry.1.saturating_add(rss_kib);
        }
    }

    accum
        .into_iter()
        .map(|(vm, (cpu, rss_kib))| (vm, (cpu, rss_kib / 1024)))
        .collect()
}

/// Compute actual host bytes allocated on disk for a Tart VM directory
/// (`<tart_home>/vms/<vm_name>`).
///
/// Uses `metadata.blocks() * 512` on Unix (reflecting sparse/APFS block allocation) and falls
/// back to `metadata.len()` on non-Unix platforms. Symlinks are never followed, and path
/// traversal characters in `vm_name` return `None`.
pub fn tart_vm_disk_used_bytes(tart_home: &Path, vm_name: &str) -> Option<u64> {
    if !is_safe_child_name(vm_name) {
        return None;
    }
    dir_disk_used_bytes(&tart_home.join("vms").join(vm_name))
}

/// Sum logical file sizes (in bytes) of regular files stored under `<tart_home>/cache/`.
///
/// Ignores symlinks and returns `0` if the cache directory does not exist.
pub fn tart_cache_used_bytes(tart_home: &Path) -> u64 {
    let cache_dir = tart_home.join("cache");
    let mut total: u64 = 0;
    let mut stack = vec![cache_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn dir_disk_used_bytes(dir: &Path) -> Option<u64> {
    let root_meta = std::fs::symlink_metadata(dir).ok()?;
    if !root_meta.file_type().is_dir() {
        return None;
    }
    let mut total: u64 = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                total = total.saturating_add(file_allocated_bytes(&meta));
            }
        }
    }
    Some(total)
}

fn file_allocated_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.blocks().saturating_mul(STAT_BLOCK_BYTES)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

fn parse_ps_line(line: &str) -> Option<(f32, u64, &str)> {
    let (pid_tok, rest) = split_next_token(line)?;
    let _pid = pid_tok.parse::<u32>().ok()?;
    let (pcpu_tok, rest) = split_next_token(rest)?;
    let pcpu = parse_non_negative_f32(pcpu_tok)?;
    let (rss_tok, rest) = split_next_token(rest)?;
    let rss_kib = rss_tok.parse::<u64>().ok()?;
    let args = rest.trim();
    if args.is_empty() {
        return None;
    }
    Some((pcpu, rss_kib, args))
}

fn split_next_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => Some((&trimmed[..idx], &trimmed[idx..])),
        None => Some((trimmed, "")),
    }
}

fn extract_tart_run_vm(args: &str) -> Option<String> {
    let mut tokens = args.split_whitespace();
    let exe = tokens.next()?;
    let exe_name = exe.rsplit('/').next().unwrap_or(exe);
    if exe_name != "tart" {
        return None;
    }
    if tokens.next()? != "run" {
        return None;
    }

    let mut after_double_dash = false;
    while let Some(tok) = tokens.next() {
        if !after_double_dash {
            if tok == "--" {
                after_double_dash = true;
                continue;
            }
            if tok.starts_with('-') {
                if !tok.contains('=') && TART_RUN_VALUE_FLAGS.contains(&tok) {
                    let _ = tokens.next();
                }
                continue;
            }
        }
        // Skip path fragments (e.g. if a `--dir` value contained spaces) and require a valid VM
        // identifier.
        if is_valid_vm_token(tok) {
            return Some(tok.to_owned());
        }
    }
    None
}

fn is_virtualization_helper(args: &str) -> bool {
    args.contains("com.apple.Virtualization.VirtualMachine")
        || args.contains("Virtualization.framework")
}

fn extract_vm_name_from_path(args: &str) -> Option<String> {
    for tok in args.split_whitespace() {
        if let Some(pos) = tok.find("/vms/") {
            let after = &tok[pos + "/vms/".len()..];
            let candidate = after.split('/').next().unwrap_or("");
            if is_valid_vm_token(candidate) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

fn is_valid_vm_token(tok: &str) -> bool {
    is_safe_child_name(tok)
        && !tok.starts_with('-')
        && !tok.contains(':')
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_safe_child_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn parse_size_mib(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().trim_end_matches(',');
    if trimmed.is_empty() {
        return None;
    }
    let last = trimmed.as_bytes().last().copied()?;
    let (num_str, multiplier_mib) = match last.to_ascii_uppercase() {
        b'M' => (&trimmed[..trimmed.len() - 1], 1.0_f64),
        b'G' => (&trimmed[..trimmed.len() - 1], 1024.0_f64),
        b'T' => (&trimmed[..trimmed.len() - 1], 1024.0_f64 * 1024.0_f64),
        b'K' => (&trimmed[..trimmed.len() - 1], 1.0_f64 / 1024.0_f64),
        b'B' => (
            &trimmed[..trimmed.len() - 1],
            1.0_f64 / (1024.0_f64 * 1024.0_f64),
        ),
        _ => (trimmed, 1.0_f64 / (1024.0_f64 * 1024.0_f64)),
    };
    let val = num_str.parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * multiplier_mib).round() as u64)
}

fn parse_non_negative_f32(raw: &str) -> Option<f32> {
    let v = raw.parse::<f32>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sysctl_loadavg() {
        let (m1, m5, m15) = parse_loadavg("{ 2.45 1.80 1.62 }\n").unwrap();
        assert!((m1 - 2.45).abs() < 0.001);
        assert!((m5 - 1.80).abs() < 0.001);
        assert!((m15 - 1.62).abs() < 0.001);

        let (b1, b5, b15) = parse_loadavg("0.50 0.25 0.10").unwrap();
        assert!((b1 - 0.50).abs() < 0.001);
        assert!((b5 - 0.25).abs() < 0.001);
        assert!((b15 - 0.10).abs() < 0.001);

        assert_eq!(parse_loadavg(""), None);
        assert_eq!(parse_loadavg("{ 1.0 2.0 }"), None);
        assert_eq!(parse_loadavg("{ -0.1 1.0 2.0 }"), None);
    }

    #[test]
    fn parses_sysctl_swapusage() {
        let sample = "total = 2048.00M  used = 512.00M  free = 1536.00M  (encrypted)\n";
        assert_eq!(parse_swapusage(sample), Some((2048, 512)));

        let zero = "total = 0.00M  used = 0.00M  free = 0.00M  (encrypted)";
        assert_eq!(parse_swapusage(zero), Some((0, 0)));

        let gib = "total = 4.00G  used = 1.50G  free = 2.50G  (encrypted)";
        assert_eq!(parse_swapusage(gib), Some((4096, 1536)));

        assert_eq!(parse_swapusage("total = 2048.00M"), None);
        assert_eq!(parse_swapusage("garbage"), None);
    }

    #[test]
    fn parses_top_cpu_usage() {
        let sample = "\
Processes: 482 total, 3 running, 479 sleeping, 2345 threads
2026/05/12 10:15:01
Load Avg: 2.45, 1.80, 1.62
CPU usage: 12.34% user, 5.67% sys, 81.99% idle
SharedLibs: 500M resident, 100M data, 50M linkedit.
";
        let pct = parse_top_cpu_usage(sample).unwrap();
        assert!((pct - 18.01).abs() < 0.01, "expected 18.01, got {pct}");

        // Idle-only fallback works too.
        let idle_only = "CPU usage: 70.0% idle\n";
        let pct2 = parse_top_cpu_usage(idle_only).unwrap();
        assert!((pct2 - 30.0).abs() < 0.01);

        assert_eq!(parse_top_cpu_usage("no cpu line here"), None);
    }

    #[test]
    fn parses_memory_pressure_q() {
        let sample = "\
The system has 34359738368 (2097152 pages with a page size of 16384).

Stats:
Pages free: 50000
System-wide memory free percentage: 64%
";
        let pressure = parse_memory_pressure(sample).unwrap();
        assert!(
            (pressure - 36.0).abs() < 0.01,
            "expected 36.0, got {pressure}"
        );

        let zero = parse_memory_pressure("System-wide memory free percentage: 100%\n").unwrap();
        assert!(zero.abs() < 0.01, "expected 0.0, got {zero}");
        let full = parse_memory_pressure("System-wide memory free percentage: 0%\n").unwrap();
        assert!((full - 100.0).abs() < 0.01, "expected 100.0, got {full}");
        assert_eq!(
            parse_memory_pressure("System-wide memory free percentage: 120%\n"),
            None
        );
        assert_eq!(parse_memory_pressure("garbage"), None);
    }

    #[test]
    fn parses_tart_ps_stats_single_vm_with_xpc_helper() {
        let sample = "\
  PID  %CPU     RSS ARGS
    1   0.0    4096 /sbin/launchd
 4521   2.5   65536 /opt/homebrew/bin/tart run --no-graphics --vnc-experimental --dir=testlab-xfer:/Users/lab/.local/share/lab-node/xfer/tl-mac-1 --suspendable tl-mac-1
 4522  85.4 4194304 /System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine
 4600   0.1    8192 /usr/bin/ssh-agent -l
";
        let stats = parse_tart_ps_stats(sample);
        assert_eq!(stats.len(), 1);
        let (cpu, rss_mib) = stats["tl-mac-1"];
        assert!((cpu - 87.9).abs() < 0.01, "expected 87.9, got {cpu}");
        assert_eq!(rss_mib, 64 + 4096);
    }

    #[test]
    fn parses_tart_ps_stats_multiple_vms_and_explicit_paths() {
        let sample = "\
  PID  %CPU     RSS ARGS
 1001  12.0 1048576 /opt/homebrew/bin/tart run --no-graphics --dir /tmp/xfer tl-mac-1
 1002  25.5 2097152 tart run tl-mac-2 --vnc
 1003  40.0 3145728 /System/Library/Frameworks/Virtualization.framework/com.apple.Virtualization.VirtualMachine /Users/lab/.tart/vms/tl-mac-1/disk.img
 1004  15.0  524288 /System/Library/Frameworks/Virtualization.framework/com.apple.Virtualization.VirtualMachine
";
        let stats = parse_tart_ps_stats(sample);
        assert_eq!(stats.len(), 2);

        // tl-mac-1 gets its tart run + path-matched Virtualization helper (12.0 + 40.0 = 52.0, 1024 + 3072 = 4096 MiB).
        let (cpu1, rss1) = stats["tl-mac-1"];
        assert!((cpu1 - 52.0).abs() < 0.01, "expected 52.0, got {cpu1}");
        assert_eq!(rss1, 4096);

        // tl-mac-2 gets its own tart run (25.5, 2048 MiB); unattributed PID 1004 is not misattributed.
        let (cpu2, rss2) = stats["tl-mac-2"];
        assert!((cpu2 - 25.5).abs() < 0.01, "expected 25.5, got {cpu2}");
        assert_eq!(rss2, 2048);
    }

    #[test]
    fn ignores_non_run_tart_commands_and_orphan_vz_helpers() {
        let sample = "\
  PID  %CPU     RSS ARGS
 2001   5.0   32768 /opt/homebrew/bin/tart list --format json
 2002  99.0 4194304 /System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine
";
        assert!(parse_tart_ps_stats(sample).is_empty());
    }

    #[test]
    fn tart_vm_disk_and_cache_used_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("vms").join("tl-mac-1");
        std::fs::create_dir_all(&vm_dir).unwrap();
        std::fs::write(vm_dir.join("config.json"), vec![b'{'; 4096]).unwrap();
        std::fs::write(vm_dir.join("nvram.bin"), vec![0xAAu8; 32 * 1024]).unwrap();

        // Sparse 512 MiB disk image with zero allocated blocks.
        let sparse = std::fs::File::create(vm_dir.join("disk.img")).unwrap();
        sparse.set_len(512 * 1024 * 1024).unwrap();
        drop(sparse);

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside.bin");
            std::fs::write(&outside, vec![0xBBu8; 64 * 1024]).unwrap();
            std::os::unix::fs::symlink(&outside, vm_dir.join("escape.bin")).unwrap();
        }

        let used = tart_vm_disk_used_bytes(tmp.path(), "tl-mac-1").unwrap();
        assert!(
            used >= 32 * 1024,
            "expected >= 32 KiB allocated, got {used}"
        );
        #[cfg(unix)]
        assert!(
            used < 10 * 1024 * 1024,
            "sparse 512 MiB disk should not inflate allocated bytes, got {used}"
        );

        assert_eq!(tart_vm_disk_used_bytes(tmp.path(), "missing"), None);
        assert_eq!(tart_vm_disk_used_bytes(tmp.path(), ".."), None);
        assert_eq!(tart_vm_disk_used_bytes(tmp.path(), "../vms"), None);

        // Cache sizing sums logical regular file sizes under `<tart_home>/cache/`.
        assert_eq!(tart_cache_used_bytes(tmp.path()), 0);
        let oci_dir = tmp.path().join("cache").join("OCIs").join("ghcr.io");
        std::fs::create_dir_all(&oci_dir).unwrap();
        std::fs::write(oci_dir.join("layer.tar"), vec![1u8; 12_345]).unwrap();
        assert_eq!(tart_cache_used_bytes(tmp.path()), 12_345);
    }

    #[test]
    fn cpu_accumulator_integrates_pcpu_for_lab_core_cpu_pct() {
        let accum = TartCpuAccumulator::new();
        let t0 = Instant::now();

        // First observation seeds baseline at 0 ns.
        let ns0 = accum.record_at("tl-mac-1", 200.0, t0);
        assert_eq!(ns0, 0);

        // 10s later at 200% unnormalized pcpu on a 4-vCPU VM -> 20s CPU time -> 50.0% normalized.
        let t1 = t0 + Duration::from_secs(10);
        let ns1 = accum.record_at("tl-mac-1", 200.0, t1);
        assert_eq!(ns1, 20_000_000_000);
        let pct1 = lab_core::stats::cpu_pct(ns0, ns1, Duration::from_secs(10), 4).unwrap();
        assert!((pct1 - 50.0).abs() < 0.01, "expected 50.0%, got {pct1}");

        // 5s later at 100% unnormalized pcpu on a 4-vCPU VM -> +5s CPU time -> 25.0% normalized.
        let t2 = t1 + Duration::from_secs(5);
        let ns2 = accum.record_at("tl-mac-1", 100.0, t2);
        assert_eq!(ns2, 25_000_000_000);
        let pct2 = lab_core::stats::cpu_pct(ns1, ns2, Duration::from_secs(5), 4).unwrap();
        assert!((pct2 - 25.0).abs() < 0.01, "expected 25.0%, got {pct2}");

        // Retaining an empty set resets state so a restarted VM starts fresh at 0 ns.
        accum.retain_running(&HashSet::new());
        let ns_reset = accum.record_at("tl-mac-1", 100.0, t2 + Duration::from_secs(5));
        assert_eq!(ns_reset, 0);
    }
}
