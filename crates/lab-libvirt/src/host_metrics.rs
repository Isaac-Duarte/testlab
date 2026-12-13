//! Linux host and per-domain performance metric samplers for `lab-libvirt`.
//!
//! All `/proc` parsers in this module are pure `&str` functions so they can be verified
//! deterministically in unit tests without reading live kernel files or sleeping.
//!
//! ## Interface & Block Device Accounting
//!
//! - **Block I/O (`/proc/diskstats`):** Counts only whole physical/virtual disks (`sd*`, `vd*`,
//!   `xvd*`, `hd*`, `nvme<c>n<n>`, `mmcblk<n>`, `rbd<n>`). Partitions (`sda1`, `nvme0n1p2`,
//!   `mmcblk0p1`), loopback (`loop*`), RAM/zram (`ram*`, `zram*`), optical/floppy (`sr*`, `fd*`),
//!   network block devices (`nbd*`), and stacked device-mapper/RAID layers (`dm-*`, `md*`) are
//!   excluded so host disk throughput is never double-counted. Sector counts are multiplied by
//!   512 bytes (the fixed Linux kernel `/proc/diskstats` sector unit).
//! - **Network I/O (`/proc/net/dev`):** Excludes loopback (`lo`), libvirt VM tap interfaces
//!   (`vnet*`), libvirt NAT bridges (`virbr*`), and container virtual interfaces (`veth*`,
//!   `docker*`, `br-*`) so guest traffic passing through both a VM tap and an uplink NIC is not
//!   double-counted. Physical NICs (`eth*`, `enp*`, `ens*`, `eno*`, `wlan*`, `wlp*`, `bond*`,
//!   `team*`) and host bridges (e.g. `br0`) are summed.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Fixed sector size reported by Linux `/proc/diskstats` (bytes).
const DISKSTATS_SECTOR_BYTES: u64 = 512;

/// Fixed block size reported by POSIX `stat.st_blocks` (bytes).
#[cfg(unix)]
const STAT_BLOCK_BYTES: u64 = 512;

/// Point-in-time Linux host performance sample for capacity telemetry and node health.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinuxHostPerfSample {
    /// Aggregate host CPU utilization percentage (`0.0..=100.0`) since the previous sample.
    ///
    /// `None` on the first sample (no baseline yet) or if `/proc/stat` could not be read.
    pub cpu_usage_pct: Option<f32>,
    /// 1-minute system load average from `/proc/loadavg`.
    pub load_avg_1m: Option<f32>,
    /// 5-minute system load average from `/proc/loadavg`.
    pub load_avg_5m: Option<f32>,
    /// 15-minute system load average from `/proc/loadavg`.
    pub load_avg_15m: Option<f32>,
    /// Total swap space in MiB from `/proc/meminfo` (`SwapTotal`).
    pub swap_total_mib: Option<u64>,
    /// Used swap space in MiB from `/proc/meminfo` (`SwapTotal - SwapFree`).
    pub swap_used_mib: Option<u64>,
    /// 10-second `some` I/O PSI percentage (`0.0..=100.0`) from `/proc/pressure/io`.
    pub io_pressure_pct: Option<f32>,
    /// 10-second `some` memory PSI percentage (`0.0..=100.0`) from `/proc/pressure/memory`.
    pub mem_pressure_pct: Option<f32>,
    /// Aggregate whole-disk read throughput in bytes/sec since the previous sample.
    pub disk_read_bytes_per_sec: Option<u64>,
    /// Aggregate whole-disk write throughput in bytes/sec since the previous sample.
    pub disk_write_bytes_per_sec: Option<u64>,
    /// Aggregate network receive throughput in bytes/sec since the previous sample.
    pub net_rx_bytes_per_sec: Option<u64>,
    /// Aggregate network transmit throughput in bytes/sec since the previous sample.
    pub net_tx_bytes_per_sec: Option<u64>,
    /// Sum of file sizes in bytes under `<data_dir>/cache/sha256/`.
    pub cache_used_bytes: u64,
}

/// Cumulative aggregate CPU jiffies parsed from the `cpu ` line of `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTotals {
    /// Sum of `user + nice + system + idle + iowait + irq + softirq + steal`.
    ///
    /// `guest` and `guest_nice` are omitted because the Linux kernel already includes them
    /// in `user` and `nice`.
    pub total: u64,
    /// Sum of `idle + iowait`.
    pub idle: u64,
}

/// Cumulative whole-disk byte counters parsed from `/proc/diskstats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskTotals {
    /// Total bytes read across counted whole disks (`sectors_read * 512`).
    pub read_bytes: u64,
    /// Total bytes written across counted whole disks (`sectors_written * 512`).
    pub write_bytes: u64,
}

/// Cumulative network byte counters parsed from `/proc/net/dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetTotals {
    /// Total bytes received across counted interfaces.
    pub rx_bytes: u64,
    /// Total bytes transmitted across counted interfaces.
    pub tx_bytes: u64,
}

/// Raw `/proc` text snapshot fed into [`LinuxPerfSampler::sample_from_raw`].
///
/// Keeping raw text ingestion separate from filesystem reads allows deterministic
/// multi-sample unit tests without touching `/proc` or sleeping.
#[derive(Debug, Clone, Default)]
pub struct LinuxProcSnapshot<'a> {
    /// Contents of `/proc/stat`, if readable.
    pub proc_stat: Option<&'a str>,
    /// Contents of `/proc/loadavg`, if readable.
    pub proc_loadavg: Option<&'a str>,
    /// Contents of `/proc/meminfo`, if readable.
    pub proc_meminfo: Option<&'a str>,
    /// Contents of `/proc/pressure/io`, if readable.
    pub proc_pressure_io: Option<&'a str>,
    /// Contents of `/proc/pressure/memory`, if readable.
    pub proc_pressure_memory: Option<&'a str>,
    /// Contents of `/proc/diskstats`, if readable.
    pub proc_diskstats: Option<&'a str>,
    /// Contents of `/proc/net/dev`, if readable.
    pub proc_net_dev: Option<&'a str>,
}

#[derive(Debug, Default)]
struct SamplerState {
    cpu: Option<CpuTotals>,
    disk: Option<(Instant, DiskTotals)>,
    net: Option<(Instant, NetTotals)>,
}

/// Stateful Linux host performance sampler computing CPU, disk, and network deltas across polls.
#[derive(Debug, Default)]
pub struct LinuxPerfSampler {
    state: Mutex<SamplerState>,
}

impl LinuxPerfSampler {
    /// Create a fresh [`LinuxPerfSampler`] with no prior counter baseline.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read `/proc` files and `<data_dir>/cache/sha256/` synchronously to produce a
    /// [`LinuxHostPerfSample`].
    ///
    /// Call from [`tokio::task::spawn_blocking`] in async contexts.
    pub fn sample_blocking(&self, data_dir: &Path) -> LinuxHostPerfSample {
        let proc_stat = std::fs::read_to_string("/proc/stat").ok();
        let proc_loadavg = std::fs::read_to_string("/proc/loadavg").ok();
        let proc_meminfo = std::fs::read_to_string("/proc/meminfo").ok();
        let proc_pressure_io = std::fs::read_to_string("/proc/pressure/io").ok();
        let proc_pressure_memory = std::fs::read_to_string("/proc/pressure/memory").ok();
        let proc_diskstats = std::fs::read_to_string("/proc/diskstats").ok();
        let proc_net_dev = std::fs::read_to_string("/proc/net/dev").ok();
        let cache_bytes = cache_used_bytes(data_dir);

        let raw = LinuxProcSnapshot {
            proc_stat: proc_stat.as_deref(),
            proc_loadavg: proc_loadavg.as_deref(),
            proc_meminfo: proc_meminfo.as_deref(),
            proc_pressure_io: proc_pressure_io.as_deref(),
            proc_pressure_memory: proc_pressure_memory.as_deref(),
            proc_diskstats: proc_diskstats.as_deref(),
            proc_net_dev: proc_net_dev.as_deref(),
        };
        self.sample_from_raw(Instant::now(), &raw, cache_bytes)
    }

    /// Parse a [`LinuxProcSnapshot`] at monotonic timestamp `now` and update internal delta
    /// baselines.
    pub fn sample_from_raw(
        &self,
        now: Instant,
        raw: &LinuxProcSnapshot<'_>,
        cache_used_bytes: u64,
    ) -> LinuxHostPerfSample {
        let curr_cpu = raw.proc_stat.and_then(parse_proc_stat_cpu);
        let load = raw.proc_loadavg.and_then(parse_loadavg);
        let swap = raw.proc_meminfo.and_then(parse_swap_mib);
        let io_pressure_pct = raw.proc_pressure_io.and_then(parse_psi_some_avg10);
        let mem_pressure_pct = raw.proc_pressure_memory.and_then(parse_psi_some_avg10);
        let curr_disk = raw.proc_diskstats.and_then(parse_diskstats);
        let curr_net = raw.proc_net_dev.and_then(parse_net_dev);

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let cpu_usage_pct = match (state.cpu, curr_cpu) {
            (Some(prev), Some(curr)) => compute_cpu_usage_pct(prev, curr),
            _ => None,
        };
        if let Some(curr) = curr_cpu {
            state.cpu = Some(curr);
        }

        let (disk_read_bytes_per_sec, disk_write_bytes_per_sec) = match (state.disk, curr_disk) {
            (Some((prev_at, prev)), Some(curr)) => match now.checked_duration_since(prev_at) {
                Some(elapsed) => (
                    compute_rate_bytes_per_sec(prev.read_bytes, curr.read_bytes, elapsed),
                    compute_rate_bytes_per_sec(prev.write_bytes, curr.write_bytes, elapsed),
                ),
                None => (None, None),
            },
            _ => (None, None),
        };
        if let Some(curr) = curr_disk {
            state.disk = Some((now, curr));
        }

        let (net_rx_bytes_per_sec, net_tx_bytes_per_sec) = match (state.net, curr_net) {
            (Some((prev_at, prev)), Some(curr)) => match now.checked_duration_since(prev_at) {
                Some(elapsed) => (
                    compute_rate_bytes_per_sec(prev.rx_bytes, curr.rx_bytes, elapsed),
                    compute_rate_bytes_per_sec(prev.tx_bytes, curr.tx_bytes, elapsed),
                ),
                None => (None, None),
            },
            _ => (None, None),
        };
        if let Some(curr) = curr_net {
            state.net = Some((now, curr));
        }
        drop(state);

        LinuxHostPerfSample {
            cpu_usage_pct,
            load_avg_1m: load.map(|(m1, _, _)| m1),
            load_avg_5m: load.map(|(_, m5, _)| m5),
            load_avg_15m: load.map(|(_, _, m15)| m15),
            swap_total_mib: swap.map(|(t, _)| t),
            swap_used_mib: swap.map(|(_, u)| u),
            io_pressure_pct,
            mem_pressure_pct,
            disk_read_bytes_per_sec,
            disk_write_bytes_per_sec,
            net_rx_bytes_per_sec,
            net_tx_bytes_per_sec,
            cache_used_bytes,
        }
    }
}

/// Parse aggregate CPU jiffies from the `cpu ` line of `/proc/stat`.
///
/// Requires at least the 4 base columns (`user`, `nice`, `system`, `idle`); optional columns
/// (`iowait`, `irq`, `softirq`, `steal`) default to `0`. `guest` and `guest_nice` (columns 8
/// and 9) are intentionally ignored because Linux already accounts for them in `user`/`nice`.
pub fn parse_proc_stat_cpu(text: &str) -> Option<CpuTotals> {
    let line = text.lines().find_map(|l| l.strip_prefix("cpu "))?;
    let mut vals = line.split_whitespace();
    let user = vals.next()?.parse::<u64>().ok()?;
    let nice = vals.next()?.parse::<u64>().ok()?;
    let system = vals.next()?.parse::<u64>().ok()?;
    let idle = vals.next()?.parse::<u64>().ok()?;
    let iowait = vals.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let irq = vals.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let softirq = vals.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let steal = vals.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);

    let idle_all = idle.saturating_add(iowait);
    let non_idle = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    let total = idle_all.saturating_add(non_idle);
    Some(CpuTotals {
        total,
        idle: idle_all,
    })
}

/// Compute aggregate CPU utilization percentage (`0.0..=100.0`) from two consecutive
/// [`CpuTotals`] snapshots.
///
/// Returns `None` if total jiffies did not advance or rolled backwards.
pub fn compute_cpu_usage_pct(prev: CpuTotals, curr: CpuTotals) -> Option<f32> {
    let total_delta = curr.total.checked_sub(prev.total)?;
    if total_delta == 0 {
        return None;
    }
    let idle_delta = curr.idle.saturating_sub(prev.idle).min(total_delta);
    let busy_delta = total_delta - idle_delta;
    let pct = ((busy_delta as f64 / total_delta as f64) * 100.0).clamp(0.0, 100.0);
    Some(pct as f32)
}

/// Parse `(load_1m, load_5m, load_15m)` from `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> Option<(f32, f32, f32)> {
    let mut fields = text.split_whitespace();
    let m1 = parse_non_negative_f32(fields.next()?)?;
    let m5 = parse_non_negative_f32(fields.next()?)?;
    let m15 = parse_non_negative_f32(fields.next()?)?;
    Some((m1, m5, m15))
}

/// Parse `(swap_total_mib, swap_used_mib)` from `/proc/meminfo` (`SwapTotal` and `SwapFree`).
///
/// Returns `None` when either field is absent or malformed.
pub fn parse_swap_mib(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
    };
    let total_kib = field("SwapTotal")?;
    let free_kib = field("SwapFree")?;
    let used_kib = total_kib.saturating_sub(free_kib);
    Some((total_kib / 1024, used_kib / 1024))
}

/// Parse the 10-second `some avg10=` stall percentage (`0.0..=100.0`) from a Linux PSI file
/// (`/proc/pressure/io` or `/proc/pressure/memory`).
pub fn parse_psi_some_avg10(text: &str) -> Option<f32> {
    for line in text.lines() {
        let mut tokens = line.split_whitespace();
        if tokens.next() != Some("some") {
            continue;
        }
        for tok in tokens {
            if let Some(raw) = tok.strip_prefix("avg10=") {
                let pct = parse_non_negative_f32(raw)?;
                return Some(pct.clamp(0.0, 100.0));
            }
        }
    }
    None
}

/// Report whether a `/proc/diskstats` device name represents a whole block disk rather than a
/// partition, loopback, RAM disk, or stacked device-mapper/RAID volume.
pub fn is_whole_physical_disk(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("dm-")
        || name.starts_with("md")
        || name.starts_with("sr")
        || name.starts_with("fd")
        || name.starts_with("nbd")
    {
        return false;
    }

    // NVMe namespaces: `nvme<controller>n<namespace>` (exclude partitions like `nvme0n1p1`
    // and multipath controller paths like `nvme0c0n1`).
    if let Some(rest) = name.strip_prefix("nvme") {
        let Some((ctrl, ns)) = rest.split_once('n') else {
            return false;
        };
        return !ctrl.is_empty()
            && ctrl.bytes().all(|b| b.is_ascii_digit())
            && !ns.is_empty()
            && ns.bytes().all(|b| b.is_ascii_digit());
    }

    // eMMC/SD whole cards: `mmcblk<n>` (exclude `mmcblk0p1`, `mmcblk0boot0`, `mmcblk0rpmb`).
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }

    // Ceph RBD whole images: `rbd<n>` (exclude `rbd0p1`).
    if let Some(rest) = name.strip_prefix("rbd") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }

    // SCSI/SATA/SAS (`sd*`), virtio (`vd*`), Xen (`xvd*`), IDE (`hd*`): whole disks end in
    // lowercase ASCII letters (`sda`, `sdab`, `vda`), while partitions end in digits (`sda1`).
    for prefix in ["xvd", "sd", "vd", "hd"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase());
        }
    }

    false
}

/// Parse aggregate whole-disk read and write byte counters from `/proc/diskstats`.
///
/// Multiplies Linux 512-byte sector counts (columns 6 and 10, 1-indexed) by 512 and skips
/// partitions, `loop*`, `ram*`, `zram*`, `dm-*`, `md*`, `sr*`, `fd*`, and `nbd*` devices.
/// Returns `None` if no matching whole-disk entries were found.
pub fn parse_diskstats(text: &str) -> Option<DiskTotals> {
    let mut read_bytes: u64 = 0;
    let mut write_bytes: u64 = 0;
    let mut matched = false;

    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_major), Some(_minor), Some(dev)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !is_whole_physical_disk(dev) {
            continue;
        }
        // Remaining fields after device name:
        // 0: reads_completed, 1: reads_merged, 2: sectors_read, 3: ms_reading,
        // 4: writes_completed, 5: writes_merged, 6: sectors_written
        let Some(sectors_read) = fields.nth(2).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(sectors_written) = fields.nth(3).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        read_bytes = read_bytes.saturating_add(sectors_read.saturating_mul(DISKSTATS_SECTOR_BYTES));
        write_bytes =
            write_bytes.saturating_add(sectors_written.saturating_mul(DISKSTATS_SECTOR_BYTES));
        matched = true;
    }

    matched.then_some(DiskTotals {
        read_bytes,
        write_bytes,
    })
}

/// Report whether a `/proc/net/dev` interface should be included in aggregate host network
/// throughput.
///
/// Excludes loopback (`lo`), libvirt guest taps (`vnet*`), libvirt NAT bridges (`virbr*`),
/// and container virtual links (`veth*`, `docker*`, `br-*`) to prevent double-counting VM and
/// container traffic alongside uplink interfaces.
pub fn is_counted_net_iface(name: &str) -> bool {
    !name.is_empty()
        && name != "lo"
        && !name.starts_with("vnet")
        && !name.starts_with("virbr")
        && !name.starts_with("veth")
        && !name.starts_with("docker")
        && !name.starts_with("br-")
}

/// Parse aggregate receive and transmit byte counters from `/proc/net/dev`.
///
/// Returns `None` if no counted network interfaces were found.
pub fn parse_net_dev(text: &str) -> Option<NetTotals> {
    let mut rx_bytes: u64 = 0;
    let mut tx_bytes: u64 = 0;
    let mut matched = false;

    for line in text.lines() {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if !is_counted_net_iface(iface) {
            continue;
        }
        let mut fields = rest.split_whitespace();
        let Some(rx) = fields.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        // After rx_bytes (index 0), skip 7 receive columns (packets..multicast) to reach tx_bytes (index 8).
        let Some(tx) = fields.nth(7).and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        rx_bytes = rx_bytes.saturating_add(rx);
        tx_bytes = tx_bytes.saturating_add(tx);
        matched = true;
    }

    matched.then_some(NetTotals { rx_bytes, tx_bytes })
}

/// Compute a byte rate (`bytes / sec`) from two monotonic counter readings and elapsed time.
///
/// Returns `None` if `elapsed` is zero or if `curr < prev` (counter reset/wrap).
pub fn compute_rate_bytes_per_sec(prev: u64, curr: u64, elapsed: Duration) -> Option<u64> {
    if elapsed.is_zero() {
        return None;
    }
    let delta = curr.checked_sub(prev)?;
    let rate = (delta as f64) / elapsed.as_secs_f64();
    if !rate.is_finite() || rate < 0.0 {
        return None;
    }
    Some(rate.round() as u64)
}

/// Sum the logical file sizes (in bytes) of regular files stored under
/// `<data_dir>/cache/sha256/`.
///
/// Ignores symlinks and returns `0` if the cache directory does not exist or cannot be read.
pub fn cache_used_bytes(data_dir: &Path) -> u64 {
    let cache_dir = data_dir.join("cache").join("sha256");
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

/// Compute actual host bytes allocated on disk for a libvirt machine directory
/// (`<data_dir>/machines/<backend_ref>`), including `qcow2` overlays, NVRAM, `swtpm`, and
/// managed-save files.
///
/// Uses `metadata.blocks() * 512` on Unix (reflecting sparse allocation accurately) and falls
/// back to `metadata.len()` on non-Unix platforms. Symlinks are never followed, and path
/// traversal characters in `backend_ref` return `None`.
pub fn domain_disk_used_bytes(data_dir: &Path, backend_ref: &str) -> Option<u64> {
    if !is_safe_child_name(backend_ref) {
        return None;
    }
    dir_disk_used_bytes(&data_dir.join("machines").join(backend_ref))
}

/// Recursively sum actual host bytes allocated on disk for all regular files inside `dir`.
///
/// Returns `None` if `dir` does not exist or is not a real directory (symlinks are refused).
pub fn dir_disk_used_bytes(dir: &Path) -> Option<u64> {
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

fn is_safe_child_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn parse_non_negative_f32(raw: &str) -> Option<f32> {
    let v = raw.parse::<f32>().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PROC_STAT_1: &str = "\
cpu  1000 100 500 8000 200 50 150 0 25 5
cpu0 500 50 250 4000 100 25 75 0 12 2
intr 123456 0 0
";

    const SAMPLE_PROC_STAT_2: &str = "\
cpu  1300 100 700 8400 300 50 150 0 40 5
cpu0 650 50 350 4200 150 25 75 0 20 2
";

    const SAMPLE_MEMINFO: &str = "\
MemTotal:       131072000 kB
MemFree:         40000000 kB
MemAvailable:    65536000 kB
SwapCached:         12000 kB
SwapTotal:        8388608 kB
SwapFree:         6291456 kB
";

    const SAMPLE_PSI_IO: &str = "\
some avg10=12.34 avg60=4.56 avg300=1.23 total=9876543
full avg10=5.00 avg60=2.00 avg300=0.50 total=1234567
";

    const SAMPLE_PSI_MEM: &str = "\
some avg10=0.75 avg60=0.25 avg300=0.10 total=45678
full avg10=0.00 avg60=0.00 avg300=0.00 total=0
";

    const SAMPLE_DISKSTATS_1: &str = "\
   7       0 loop0 100 0 4000 10 0 0 0 0 0 0 0
   1       0 ram0 50 0 2000 5 0 0 0 0 0 0 0
 252       0 zram0 50 0 2000 5 10 0 400 5 0 0 0
 259       0 nvme0n1 1000 10 20000 500 500 5 10000 300 0 100 800
 259       1 nvme0n1p1 200 0 4000 100 100 0 2000 50 0 20 150
 259       2 nvme0n1p2 800 10 16000 400 400 5 8000 250 0 80 650
 253       0 dm-0 800 0 16000 400 400 0 8000 250 0 80 650
   8       0 sda 400 0 4000 100 200 0 2000 80 0 50 180
   8       1 sda1 400 0 4000 100 200 0 2000 80 0 50 180
  11       0 sr0 10 0 100 5 0 0 0 0 0 0 0
";

    const SAMPLE_DISKSTATS_2: &str = "\
   7       0 loop0 200 0 9000 20 0 0 0 0 0 0 0
 259       0 nvme0n1 1100 10 24000 550 600 5 12000 350 0 120 900
 259       1 nvme0n1p1 250 0 6000 120 150 0 3000 70 0 30 190
 253       0 dm-0 900 0 20000 450 500 0 10000 300 0 100 750
   8       0 sda 450 0 4000 100 250 0 4000 100 0 60 200
   8       1 sda1 450 0 4000 100 250 0 4000 100 0 60 200
";

    const SAMPLE_NET_DEV_1: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999   10000    0    0    0     0          0         0  9999999   10000    0    0    0     0       0          0
  enp3s0: 1000000  1000    0    0    0     0          0         0   500000     800    0    0    0     0       0          0
  eth1:    200000   200    0    0    0     0          0         0   100000     100    0    0    0     0       0          0
 vnet0:  50000000  5000    0    0    0     0          0         0 40000000    4000    0    0    0     0       0          0
virbr0:  50000000  5000    0    0    0     0          0         0 40000000    4000    0    0    0     0       0          0
docker0:  1000000   500    0    0    0     0          0         0  1000000     500    0    0    0     0       0          0
br-abcd12: 500000   200    0    0    0     0          0         0   500000     200    0    0    0     0       0          0
veth99a:   250000   100    0    0    0     0          0         0   250000     100    0    0    0     0       0          0
";

    const SAMPLE_NET_DEV_2: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 19999999  20000    0    0    0     0          0         0 19999999   20000    0    0    0     0       0          0
  enp3s0: 1400000  1400    0    0    0     0          0         0   700000    1000    0    0    0     0       0          0
  eth1:    300000   300    0    0    0     0          0         0   200000     200    0    0    0     0       0          0
 vnet0:  90000000  9000    0    0    0     0          0         0 80000000    8000    0    0    0     0       0          0
virbr0:  90000000  9000    0    0    0     0          0         0 80000000    8000    0    0    0     0       0          0
";

    #[test]
    fn parses_proc_stat_cpu_and_computes_delta_pct() {
        let t1 = parse_proc_stat_cpu(SAMPLE_PROC_STAT_1).unwrap();
        // total = 1000+100+500+8000+200+50+150+0 = 10000, idle = 8000+200 = 8200
        assert_eq!(
            t1,
            CpuTotals {
                total: 10_000,
                idle: 8_200,
            }
        );
        let t2 = parse_proc_stat_cpu(SAMPLE_PROC_STAT_2).unwrap();
        // total = 1300+100+700+8400+300+50+150+0 = 11000, idle = 8400+300 = 8700
        // delta total = 1000, delta idle = 500 -> 50.0% busy
        assert_eq!(
            t2,
            CpuTotals {
                total: 11_000,
                idle: 8_700,
            }
        );
        let pct = compute_cpu_usage_pct(t1, t2).unwrap();
        assert!((pct - 50.0).abs() < 0.01, "expected 50.0%, got {pct}");

        // Zero delta or counter regression returns None.
        assert_eq!(compute_cpu_usage_pct(t1, t1), None);
        assert_eq!(compute_cpu_usage_pct(t2, t1), None);
        assert_eq!(parse_proc_stat_cpu("cpu0 1 2 3 4\n"), None);
        assert_eq!(parse_proc_stat_cpu("cpu  1 2 3\n"), None);
    }

    #[test]
    fn parses_loadavg() {
        let (m1, m5, m15) = parse_loadavg("1.25 0.98 0.50 2/543 12345\n").unwrap();
        assert!((m1 - 1.25).abs() < 0.001);
        assert!((m5 - 0.98).abs() < 0.001);
        assert!((m15 - 0.50).abs() < 0.001);

        assert_eq!(parse_loadavg(""), None);
        assert_eq!(parse_loadavg("1.0 2.0"), None);
        assert_eq!(parse_loadavg("-1.0 2.0 3.0"), None);
        assert_eq!(parse_loadavg("NaN 2.0 3.0"), None);
    }

    #[test]
    fn parses_swap_mib() {
        // 8388608 KiB = 8192 MiB total; 6291456 KiB = 6144 MiB free -> 2048 MiB used
        assert_eq!(parse_swap_mib(SAMPLE_MEMINFO), Some((8192, 2048)));
        assert_eq!(
            parse_swap_mib("SwapTotal: 0 kB\nSwapFree: 0 kB\n"),
            Some((0, 0))
        );
        // Free > Total saturates to 0 used.
        assert_eq!(
            parse_swap_mib("SwapTotal: 1024 kB\nSwapFree: 4096 kB\n"),
            Some((1, 0))
        );
        assert_eq!(parse_swap_mib("SwapTotal: 1024 kB\n"), None);
        assert_eq!(parse_swap_mib(""), None);
    }

    #[test]
    fn parses_psi_some_avg10() {
        let io = parse_psi_some_avg10(SAMPLE_PSI_IO).unwrap();
        assert!((io - 12.34).abs() < 0.001);
        let mem = parse_psi_some_avg10(SAMPLE_PSI_MEM).unwrap();
        assert!((mem - 0.75).abs() < 0.001);

        // Clamps above 100.0 and ignores `full` line when `some` is absent.
        let clamped = parse_psi_some_avg10("some avg10=120.5 avg60=0.0\n").unwrap();
        assert!(
            (clamped - 100.0).abs() < 0.001,
            "expected 100.0, got {clamped}"
        );
        assert_eq!(parse_psi_some_avg10("full avg10=5.0 avg60=1.0\n"), None);
        assert_eq!(parse_psi_some_avg10(""), None);
    }

    #[test]
    fn filters_whole_physical_disks_and_parses_diskstats() {
        for whole in [
            "sda", "sdb", "sdab", "vda", "xvda", "hda", "nvme0n1", "nvme1n2", "mmcblk0", "rbd0",
        ] {
            assert!(
                is_whole_physical_disk(whole),
                "expected whole disk: {whole}"
            );
        }
        for excluded in [
            "",
            "sda1",
            "sda12",
            "vda2",
            "xvda1",
            "nvme0n1p1",
            "nvme0c0n1",
            "mmcblk0p1",
            "mmcblk0boot0",
            "rbd0p1",
            "loop0",
            "ram0",
            "zram0",
            "dm-0",
            "md0",
            "sr0",
            "fd0",
            "nbd0",
        ] {
            assert!(
                !is_whole_physical_disk(excluded),
                "expected excluded device: {excluded}"
            );
        }

        // Only nvme0n1 (20000 read, 10000 write) + sda (4000 read, 2000 write) are summed.
        let d1 = parse_diskstats(SAMPLE_DISKSTATS_1).unwrap();
        assert_eq!(
            d1,
            DiskTotals {
                read_bytes: (20_000 + 4_000) * 512,
                write_bytes: (10_000 + 2_000) * 512,
            }
        );

        let d2 = parse_diskstats(SAMPLE_DISKSTATS_2).unwrap();
        assert_eq!(
            d2,
            DiskTotals {
                read_bytes: (24_000 + 4_000) * 512,
                write_bytes: (12_000 + 4_000) * 512,
            }
        );

        assert_eq!(parse_diskstats("7 0 loop0 1 0 2 0 0 0 0 0\n"), None);
    }

    #[test]
    fn filters_and_parses_net_dev() {
        for counted in ["eth0", "enp3s0", "ens18", "eno1", "wlan0", "bond0", "br0"] {
            assert!(is_counted_net_iface(counted), "expected counted: {counted}");
        }
        for excluded in [
            "",
            "lo",
            "vnet0",
            "vnet12",
            "virbr0",
            "virbr0-nic",
            "veth1234",
            "docker0",
            "br-a1b2c3",
        ] {
            assert!(
                !is_counted_net_iface(excluded),
                "expected excluded: {excluded}"
            );
        }

        // Only enp3s0 + eth1 are summed.
        let n1 = parse_net_dev(SAMPLE_NET_DEV_1).unwrap();
        assert_eq!(
            n1,
            NetTotals {
                rx_bytes: 1_200_000,
                tx_bytes: 600_000,
            }
        );
        let n2 = parse_net_dev(SAMPLE_NET_DEV_2).unwrap();
        assert_eq!(
            n2,
            NetTotals {
                rx_bytes: 1_700_000,
                tx_bytes: 900_000,
            }
        );
        assert_eq!(parse_net_dev("lo: 1 2 3 4 5 6 7 8 9 10\n"), None);
    }

    #[test]
    fn sampler_computes_first_and_second_sample_deltas() {
        let sampler = LinuxPerfSampler::new();
        let t0 = Instant::now();
        let snap1 = LinuxProcSnapshot {
            proc_stat: Some(SAMPLE_PROC_STAT_1),
            proc_loadavg: Some("2.50 1.75 1.10 3/400 999"),
            proc_meminfo: Some(SAMPLE_MEMINFO),
            proc_pressure_io: Some(SAMPLE_PSI_IO),
            proc_pressure_memory: Some(SAMPLE_PSI_MEM),
            proc_diskstats: Some(SAMPLE_DISKSTATS_1),
            proc_net_dev: Some(SAMPLE_NET_DEV_1),
        };
        let first = sampler.sample_from_raw(t0, &snap1, 123_456);
        assert_eq!(first.cpu_usage_pct, None);
        assert_eq!(first.disk_read_bytes_per_sec, None);
        assert_eq!(first.disk_write_bytes_per_sec, None);
        assert_eq!(first.net_rx_bytes_per_sec, None);
        assert_eq!(first.net_tx_bytes_per_sec, None);
        assert!((first.load_avg_1m.unwrap() - 2.50).abs() < 0.001);
        assert!((first.load_avg_5m.unwrap() - 1.75).abs() < 0.001);
        assert!((first.load_avg_15m.unwrap() - 1.10).abs() < 0.001);
        assert_eq!(first.swap_total_mib, Some(8192));
        assert_eq!(first.swap_used_mib, Some(2048));
        assert!((first.io_pressure_pct.unwrap() - 12.34).abs() < 0.001);
        assert!((first.mem_pressure_pct.unwrap() - 0.75).abs() < 0.001);
        assert_eq!(first.cache_used_bytes, 123_456);

        let snap2 = LinuxProcSnapshot {
            proc_stat: Some(SAMPLE_PROC_STAT_2),
            proc_loadavg: Some("3.00 2.00 1.25 4/410 1001"),
            proc_meminfo: Some(SAMPLE_MEMINFO),
            proc_pressure_io: Some(SAMPLE_PSI_IO),
            proc_pressure_memory: Some(SAMPLE_PSI_MEM),
            proc_diskstats: Some(SAMPLE_DISKSTATS_2),
            proc_net_dev: Some(SAMPLE_NET_DEV_2),
        };
        // 2 seconds later:
        // - CPU: 50.0%
        // - Disk read delta = 4000 * 512 = 2_048_000 bytes / 2s = 1_024_000 B/s
        // - Disk write delta = 4000 * 512 = 2_048_000 bytes / 2s = 1_024_000 B/s
        // - Net rx delta = 500_000 bytes / 2s = 250_000 B/s
        // - Net tx delta = 300_000 bytes / 2s = 150_000 B/s
        let second = sampler.sample_from_raw(t0 + Duration::from_secs(2), &snap2, 654_321);
        assert!((second.cpu_usage_pct.unwrap() - 50.0).abs() < 0.01);
        assert_eq!(second.disk_read_bytes_per_sec, Some(1_024_000));
        assert_eq!(second.disk_write_bytes_per_sec, Some(1_024_000));
        assert_eq!(second.net_rx_bytes_per_sec, Some(250_000));
        assert_eq!(second.net_tx_bytes_per_sec, Some(150_000));
        assert_eq!(second.cache_used_bytes, 654_321);
    }

    #[test]
    fn cache_used_bytes_sums_regular_files_and_skips_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(cache_used_bytes(tmp.path()), 0);

        let sha_dir = tmp.path().join("cache").join("sha256");
        std::fs::create_dir_all(&sha_dir).unwrap();
        std::fs::write(sha_dir.join("a.qcow2"), vec![0u8; 1000]).unwrap();
        std::fs::write(sha_dir.join("b.iso"), vec![1u8; 2500]).unwrap();

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside.bin");
            std::fs::write(&outside, vec![2u8; 9999]).unwrap();
            std::os::unix::fs::symlink(&outside, sha_dir.join("link.qcow2")).unwrap();
        }

        assert_eq!(cache_used_bytes(tmp.path()), 3500);
    }

    #[test]
    fn domain_disk_used_bytes_handles_nested_files_sparse_files_and_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let vm_dir = tmp.path().join("machines").join("tl-win11");
        std::fs::create_dir_all(vm_dir.join("swtpm")).unwrap();
        std::fs::write(vm_dir.join("disk0.qcow2"), vec![0xAAu8; 64 * 1024]).unwrap();
        std::fs::write(vm_dir.join("VARS.qcow2"), vec![0xBBu8; 16 * 1024]).unwrap();
        std::fs::write(
            vm_dir.join("swtpm").join("tpm2-00.permall"),
            vec![0xCCu8; 4096],
        )
        .unwrap();

        // Create a 1 GiB sparse file with zero allocated blocks to ensure `blocks() * 512`
        // reflects host disk usage instead of apparent length on Unix.
        let sparse = std::fs::File::create(vm_dir.join("sparse.qcow2")).unwrap();
        sparse.set_len(1024 * 1024 * 1024).unwrap();
        drop(sparse);

        #[cfg(unix)]
        {
            let outside = tmp.path().join("secret.img");
            std::fs::write(&outside, vec![0xDDu8; 128 * 1024]).unwrap();
            std::os::unix::fs::symlink(&outside, vm_dir.join("escape.img")).unwrap();
        }

        let used = domain_disk_used_bytes(tmp.path(), "tl-win11").unwrap();
        assert!(
            used >= 80 * 1024,
            "expected >= 80 KiB allocated, got {used}"
        );
        #[cfg(unix)]
        assert!(
            used < 10 * 1024 * 1024,
            "sparse 1 GiB file should not inflate allocated bytes, got {used}"
        );

        // Missing or unsafe backend_ref returns None.
        assert_eq!(domain_disk_used_bytes(tmp.path(), "nonexistent"), None);
        assert_eq!(domain_disk_used_bytes(tmp.path(), ""), None);
        assert_eq!(domain_disk_used_bytes(tmp.path(), ".."), None);
        assert_eq!(domain_disk_used_bytes(tmp.path(), "../machines"), None);
        assert_eq!(domain_disk_used_bytes(tmp.path(), "a/b"), None);
    }
}
