//! Host capacity (RAM, disk, CPU, GPU) for the capacity meter and RAM admission control.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{GpuInfo, HostCapacity, LabError, LabResult};

#[async_trait]
pub trait HostProbe: Send + Sync {
    async fn capacity(&self) -> LabResult<HostCapacity>;
}

/// Reads the real host: `/proc/meminfo`, statvfs(data_dir), `nvidia-smi`.
pub struct SystemProbe {
    pub data_dir: PathBuf,
    pub memory_reserve_mib: u64,
}

#[async_trait]
impl HostProbe for SystemProbe {
    async fn capacity(&self) -> LabResult<HostCapacity> {
        let meminfo = tokio::fs::read_to_string("/proc/meminfo")
            .await
            .map_err(crate::error::internal)?;
        let (memory_total_mib, memory_available_mib) =
            parse_meminfo(&meminfo).ok_or_else(|| {
                LabError::Other("couldn't parse MemTotal/MemAvailable from /proc/meminfo".into())
            })?;
        let (disk_total_gib, disk_free_gib) = disk_usage(&self.data_dir)?;
        let cpu_threads = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        Ok(HostCapacity {
            hostname: hostname().await,
            memory_total_mib,
            memory_available_mib,
            memory_reserved_mib: self.memory_reserve_mib,
            disk_total_gib,
            disk_free_gib,
            cpu_threads,
            gpu: nvidia_gpu().await,
            storage: vec![],
        })
    }
}

/// The kernel's host name (Linux), else `/etc/hostname`, else "localhost".
pub async fn hostname() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(s) = tokio::fs::read_to_string(path).await
            && !s.trim().is_empty()
        {
            return s.trim().to_owned();
        }
    }
    "localhost".into()
}

/// `(MemTotal, MemAvailable)` in MiB.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kib| kib / 1024)
    };
    Some((field("MemTotal")?, field("MemAvailable")?))
}

/// `(total, free-for-unprivileged)` GiB of the filesystem holding `dir` (or its nearest
/// existing ancestor, so a not-yet-created data dir still reports something useful).
fn disk_usage(dir: &Path) -> LabResult<(u64, u64)> {
    let mut p = dir;
    while !p.exists() {
        p = p.parent().unwrap_or(Path::new("/"));
    }
    let st = rustix::fs::statvfs(p).map_err(|e| crate::error::internal(std::io::Error::from(e)))?;
    let frag = st.f_frsize;
    let gib = 1024 * 1024 * 1024;
    Ok((st.f_blocks * frag / gib, st.f_bavail * frag / gib))
}

const NVIDIA_QUERY: &[&str] = &[
    "--query-gpu=name,memory.total,memory.used,utilization.gpu,encoder.stats.sessionCount",
    "--format=csv,noheader,nounits",
];

/// First GPU reported by `nvidia-smi`, or None if it's missing or fails.
async fn nvidia_gpu() -> Option<GpuInfo> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("nvidia-smi")
            .args(NVIDIA_QUERY)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_nvidia_smi(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_nvidia_smi(csv: &str) -> Option<GpuInfo> {
    let line = csv.lines().find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split(',').map(str::trim).collect();
    if cols.len() < 5 {
        return None;
    }
    // "[N/A]" (or "[Not Supported]") → 0
    let num = |s: &str| s.parse::<f64>().map(|v| v as u64).unwrap_or(0);
    Some(GpuInfo {
        name: cols[0].to_owned(),
        memory_total_mib: num(cols[1]),
        memory_used_mib: num(cols[2]),
        utilization_pct: num(cols[3]) as u32,
        encoder_sessions: num(cols[4]) as u32,
    })
}

/// RAM admission control: may a machine needing `need_mib` start now?
/// `pending_mib` is memory promised to machines that are starting but not yet using RAM.
pub fn admit_memory(cap: &HostCapacity, need_mib: u64, pending_mib: u64) -> LabResult<()> {
    let usable = cap
        .memory_available_mib
        .saturating_sub(cap.memory_reserved_mib)
        .saturating_sub(pending_mib);
    if usable >= need_mib {
        return Ok(());
    }
    let short = need_mib - usable;
    Err(LabError::Capacity {
        message: format!(
            "the host can't fit {} of RAM right now (only {} free after the {} reserved for other services)",
            gib(need_mib),
            gib(usable),
            gib(cap.memory_reserved_mib),
        ),
        hint: Some(format!(
            "Free at least {} of RAM: stop a running machine you don't need, or pick a smaller size.",
            gib(short)
        )),
    })
}

/// MiB → "3.5 GiB" / "512 MiB".
pub fn gib(mib: u64) -> String {
    if mib < 1024 {
        format!("{mib} MiB")
    } else if mib.is_multiple_of(1024) {
        format!("{} GiB", mib / 1024)
    } else {
        format!("{:.1} GiB", mib as f64 / 1024.0)
    }
}

/// A probe that returns a fixed value (tests, dev).
pub struct FixedProbe(pub std::sync::Mutex<HostCapacity>);

impl FixedProbe {
    pub fn new(cap: HostCapacity) -> Self {
        Self(std::sync::Mutex::new(cap))
    }
    pub fn set_available(&self, mib: u64) {
        self.0.lock().unwrap().memory_available_mib = mib;
    }
}

#[async_trait]
impl HostProbe for FixedProbe {
    async fn capacity(&self) -> LabResult<HostCapacity> {
        Ok(self.0.lock().unwrap().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo() {
        let t = "MemTotal:       131072000 kB\nMemFree:  1 kB\nMemAvailable:   65536000 kB\n";
        assert_eq!(parse_meminfo(t), Some((128000, 64000)));
        assert_eq!(parse_meminfo("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn nvidia_csv() {
        let g = parse_nvidia_smi("NVIDIA RTX A6000, 49140, 1234, 7, [N/A]\n").unwrap();
        assert_eq!(g.name, "NVIDIA RTX A6000");
        assert_eq!(g.memory_total_mib, 49140);
        assert_eq!(g.memory_used_mib, 1234);
        assert_eq!(g.utilization_pct, 7);
        assert_eq!(g.encoder_sessions, 0);
        assert!(parse_nvidia_smi("").is_none());
    }

    #[test]
    fn admission_hint_names_amount() {
        let cap = HostCapacity {
            hostname: "h".into(),
            memory_total_mib: 65536,
            memory_available_mib: 20480,
            memory_reserved_mib: 16384,
            disk_total_gib: 1,
            disk_free_gib: 1,
            cpu_threads: 1,
            gpu: None,
            storage: vec![],
        };
        assert!(admit_memory(&cap, 4096, 0).is_ok());
        let e = admit_memory(&cap, 8192, 0).unwrap_err();
        assert_eq!(e.code(), "capacity");
        assert!(
            e.hint().unwrap().contains("Free at least 4 GiB"),
            "{:?}",
            e.hint()
        );
    }

    #[tokio::test]
    async fn system_probe_reads_this_host() {
        let p = SystemProbe {
            data_dir: "/nonexistent/testlab".into(),
            memory_reserve_mib: 1,
        };
        let c = p.capacity().await.unwrap();
        assert!(c.memory_total_mib > 0);
        assert!(c.disk_total_gib > 0);
        assert!(c.cpu_threads > 0);
        assert!(!c.hostname.is_empty());
    }
}
