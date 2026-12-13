//! Host hardware capacity probing for Apple Silicon macOS nodes (`sysctl`, `vm_stat`, and
//! `rustix::fs::statvfs` for APFS disk capacity).
//!
//! All text parsers are pure functions so they run and are tested on Linux CI without macOS.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lab_core::NodeCapacity;

use crate::node::host_metrics::MacPerfSampler;

/// Abstraction over reading the Mac node's live CPU, RAM, and disk metrics.
#[async_trait]
pub trait HostMetrics: Send + Sync {
    /// Sample current node capacity, embedding `max_vms`, `running_vms`, and `cached_images`.
    async fn sample(
        &self,
        max_vms: u32,
        running_vms: u32,
        cached_images: Vec<String>,
    ) -> NodeCapacity;
}

/// Live macOS host probe backed by BSD utilities (`hostname`, `sysctl`, `pagesize`, `vm_stat`,
/// `top`, `memory_pressure`) and POSIX `rustix::fs::statvfs` for filesystem capacity.
pub struct MacOsMetrics {
    pub memory_reserve_mib: u64,
    pub tart_home: PathBuf,
    perf: MacPerfSampler,
}

impl MacOsMetrics {
    /// Build a [`MacOsMetrics`] probe using `$TART_HOME`, else `$HOME/.tart`, else `/`.
    pub fn new(memory_reserve_mib: u64) -> Self {
        let tart_home =
            crate::node::config::resolve_tart_home_env().unwrap_or_else(|| PathBuf::from("/"));
        let perf = MacPerfSampler::new(&tart_home);
        Self {
            memory_reserve_mib,
            tart_home,
            perf,
        }
    }
}

#[async_trait]
impl HostMetrics for MacOsMetrics {
    async fn sample(
        &self,
        max_vms: u32,
        running_vms: u32,
        cached_images: Vec<String>,
    ) -> NodeCapacity {
        let tart_home = self.tart_home.clone();
        let (hostname_out, cpu_out, mem_out, page_out, vm_stat_out, disk_res, perf_sample) = tokio::join!(
            run_stdout("hostname", &[]),
            run_stdout("sysctl", &["-n", "hw.logicalcpu"]),
            run_stdout("sysctl", &["-n", "hw.memsize"]),
            run_stdout("pagesize", &[]),
            run_stdout("vm_stat", &[]),
            tokio::task::spawn_blocking(move || probe_disk_gib(&tart_home)),
            self.perf.sample(),
        );

        let hostname = hostname_out
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mac-node".into());

        let cpu_threads = cpu_out.and_then(|s| parse_sysctl_u64(&s)).map_or_else(
            || {
                std::thread::available_parallelism()
                    .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            },
            |n| u32::try_from(n).unwrap_or(u32::MAX),
        );

        let total_bytes = mem_out.and_then(|s| parse_sysctl_u64(&s)).unwrap_or(0);
        let memory_total_mib = total_bytes / (1024 * 1024);

        let page_size = page_out
            .and_then(|s| parse_sysctl_u64(&s))
            .unwrap_or(16_384);
        let memory_available_mib = vm_stat_out
            .and_then(|s| parse_vm_stat_available_bytes(&s, page_size))
            .map_or(0, |b| b / (1024 * 1024))
            .min(memory_total_mib);

        let (disk_total_gib, disk_free_gib) = disk_res.ok().flatten().unwrap_or((0, 0));

        NodeCapacity {
            hostname,
            memory_total_mib,
            memory_available_mib,
            memory_reserved_mib: self.memory_reserve_mib,
            disk_total_gib,
            disk_free_gib,
            cpu_threads,
            max_vms,
            running_vms,
            cached_images,
            cpu_usage_pct: perf_sample.cpu_usage_pct,
            load_avg_1m: perf_sample.load_avg_1m,
            load_avg_5m: perf_sample.load_avg_5m,
            load_avg_15m: perf_sample.load_avg_15m,
            swap_total_mib: perf_sample.swap_total_mib,
            swap_used_mib: perf_sample.swap_used_mib,
            mem_pressure_pct: perf_sample.mem_pressure_pct,
            cache_used_bytes: Some(perf_sample.cache_used_bytes),
            ..NodeCapacity::default()
        }
    }
}

/// Probe `(total_gib, free_gib)` for the filesystem backing `path` using `rustix::fs::statvfs`.
///
/// Walks up to the nearest existing ancestor directory when `path` does not exist yet.
pub fn probe_disk_gib(path: &Path) -> Option<(u64, u64)> {
    lab_node_proto::fsutil::probe_disk_gib(path)
}

const METRICS_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const METRICS_CMD_MAX_BYTES: usize = 64 * 1024;

async fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = lab_node_proto::process::run_bounded_command(
        program,
        args,
        None,
        METRICS_CMD_MAX_BYTES,
        METRICS_CMD_MAX_BYTES,
        METRICS_CMD_TIMEOUT,
    )
    .await
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse an unsigned integer from `sysctl -n ...` or `pagesize`.
pub fn parse_sysctl_u64(stdout: &str) -> Option<u64> {
    stdout.trim().parse::<u64>().ok()
}

/// Parse available RAM in bytes from macOS `vm_stat` output:
/// `page_size * (Pages free + Pages inactive + Pages speculative)`.
///
/// If the header line contains `page size of N bytes`, that value takes precedence over
/// `default_page_size`.
pub fn parse_vm_stat_available_bytes(stdout: &str, default_page_size: u64) -> Option<u64> {
    let mut page_size = default_page_size;
    let mut free = None;
    let mut inactive = None;
    let mut speculative = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(pos) = trimmed.find("page size of ") {
            let rest = &trimmed[pos + "page size of ".len()..];
            if let Some(num) = rest.split_whitespace().next()
                && let Ok(parsed) = num.parse::<u64>()
                && parsed > 0
            {
                page_size = parsed;
            }
            continue;
        }
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let digits = val.trim().trim_end_matches('.');
        let Ok(count) = digits.parse::<u64>() else {
            continue;
        };
        match key.trim() {
            "Pages free" => free = Some(count),
            "Pages inactive" => inactive = Some(count),
            "Pages speculative" => speculative = Some(count),
            _ => {}
        }
    }

    if free.is_none() && inactive.is_none() && speculative.is_none() {
        return None;
    }
    let pages = free
        .unwrap_or(0)
        .saturating_add(inactive.unwrap_or(0))
        .saturating_add(speculative.unwrap_or(0));
    Some(pages.saturating_mul(page_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_apple_silicon_vm_stat() {
        let sample = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                              12345.
Pages active:                           900000.
Pages inactive:                         800000.
Pages speculative:                       25000.
Pages wired down:                       300000.
";
        let bytes = parse_vm_stat_available_bytes(sample, 4096).unwrap();
        assert_eq!(bytes, (12_345 + 800_000 + 25_000) * 16_384);
        assert_eq!(parse_vm_stat_available_bytes("garbage", 16384), None);
    }

    #[test]
    fn probes_disk_gib_via_statvfs_with_ancestor_fallback() {
        let (total_gib, free_gib) = probe_disk_gib(Path::new("/")).unwrap();
        assert!(total_gib > 0);
        assert!(free_gib <= total_gib);

        let missing = Path::new("/nonexistent-testlab-tart-home/nested/dir");
        let (fallback_total, fallback_free) = probe_disk_gib(missing).unwrap();
        assert!(fallback_total > 0);
        assert!(fallback_free <= fallback_total);
    }

    #[test]
    fn parses_sysctl_values() {
        assert_eq!(parse_sysctl_u64("51539607552\n"), Some(51_539_607_552));
        assert_eq!(parse_sysctl_u64("14\n"), Some(14));
        assert_eq!(parse_sysctl_u64("nope"), None);
    }
}
