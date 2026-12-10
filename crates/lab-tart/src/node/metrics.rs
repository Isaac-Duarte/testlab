//! Host hardware capacity probing for Apple Silicon macOS nodes (`sysctl`, `vm_stat`, `df -k`).
//!
//! All text parsers are pure functions so they run and are tested on Linux CI without macOS.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use lab_core::NodeCapacity;
use tokio::process::Command;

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

/// Live macOS host probe backed by BSD utilities (`hostname`, `sysctl`, `pagesize`, `vm_stat`, `df -k`).
pub struct MacOsMetrics {
    pub memory_reserve_mib: u64,
    pub tart_home: PathBuf,
}

impl MacOsMetrics {
    /// Build a [`MacOsMetrics`] probe using `$TART_HOME`, else `$HOME/.tart`, else `/`.
    pub fn new(memory_reserve_mib: u64) -> Self {
        let tart_home = std::env::var_os("TART_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".tart")))
            .unwrap_or_else(|| PathBuf::from("/"));
        Self {
            memory_reserve_mib,
            tart_home,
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
        let hostname = run_stdout("hostname", &[])
            .await
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "mac-node".into());

        let cpu_threads = run_stdout("sysctl", &["-n", "hw.logicalcpu"])
            .await
            .and_then(|s| parse_sysctl_u64(&s))
            .map_or_else(
                || std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
                |n| n as u32,
            );

        let total_bytes = run_stdout("sysctl", &["-n", "hw.memsize"])
            .await
            .and_then(|s| parse_sysctl_u64(&s))
            .unwrap_or(0);
        let memory_total_mib = total_bytes / (1024 * 1024);

        let page_size = run_stdout("pagesize", &[])
            .await
            .and_then(|s| parse_sysctl_u64(&s))
            .unwrap_or(16_384);
        let memory_available_mib = run_stdout("vm_stat", &[])
            .await
            .and_then(|s| parse_vm_stat_available_bytes(&s, page_size))
            .map_or(0, |b| b / (1024 * 1024))
            .min(memory_total_mib);

        let df_target = nearest_existing_dir(&self.tart_home);
        let target_str = df_target.to_string_lossy().into_owned();
        let (disk_total_gib, disk_free_gib) = run_stdout("df", &["-k", &target_str])
            .await
            .and_then(|s| parse_df_k_gib(&s))
            .unwrap_or((0, 0));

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
        }
    }
}

fn nearest_existing_dir(path: &Path) -> &Path {
    let mut cur = path;
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            return Path::new("/");
        };
        if parent.as_os_str().is_empty() {
            return Path::new("/");
        }
        cur = parent;
    }
    cur
}

async fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().await.ok()?;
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

/// Parse `(total_gib, free_gib)` from macOS BSD `df -k <path>` output.
///
/// Expected columns: `Filesystem 1024-blocks Used Available Capacity ...`
pub fn parse_df_k_gib(stdout: &str) -> Option<(u64, u64)> {
    let line = stdout.lines().skip(1).find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return None;
    }
    // Some mount names contain spaces on macOS; find the first numeric 1024-blocks column.
    let idx = cols.iter().position(|c| c.parse::<u64>().is_ok())?;
    let total_kib = cols.get(idx)?.parse::<u64>().ok()?;
    let avail_kib = cols.get(idx + 2)?.parse::<u64>().ok()?;
    let kib_per_gib = 1024 * 1024;
    Some((total_kib / kib_per_gib, avail_kib / kib_per_gib))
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
    fn parses_macos_bsd_df_k() {
        let sample = "\
Filesystem     1024-blocks      Used Available Capacity iused     ifree %iused  Mounted on
/dev/disk3s1s1   971350180 412000000 524288000    44%  400000 429000000    0%   /
";
        let (total_gib, free_gib) = parse_df_k_gib(sample).unwrap();
        assert_eq!(total_gib, 971_350_180 / (1024 * 1024));
        assert_eq!(free_gib, 500);
        assert_eq!(parse_df_k_gib("Filesystem\n"), None);
    }

    #[test]
    fn parses_sysctl_values() {
        assert_eq!(parse_sysctl_u64("51539607552\n"), Some(51_539_607_552));
        assert_eq!(parse_sysctl_u64("14\n"), Some(14));
        assert_eq!(parse_sysctl_u64("nope"), None);
    }
}
