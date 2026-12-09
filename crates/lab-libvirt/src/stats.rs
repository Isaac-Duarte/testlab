//! Live CPU and memory statistics for running libvirt domains.

use std::collections::HashMap;
use std::time::Duration;

use lab_core::{DomainSample, LabResult};
use virt::connect::Connect;
use virt::domain::MemoryStat;
use virt::sys;

use crate::connection::{Inner, class_of};
use crate::error::from_virt;
use crate::guard::DomainClass;

/// Extract live guest RAM used (MiB) from libvirt's balloon/guest memory statistics.
///
/// Prefers `VIR_DOMAIN_MEMORY_STAT_USABLE` (which excludes reclaimable page cache) and falls
/// back to `VIR_DOMAIN_MEMORY_STAT_UNUSED`. Returns `None` when the guest does not report
/// either stat.
pub fn memory_used_mib(total_kib: u64, stats: &[MemoryStat]) -> Option<u64> {
    let find = |tag: u32| stats.iter().find(|s| s.tag == tag).map(|s| s.val);
    let free_kib = find(sys::VIR_DOMAIN_MEMORY_STAT_USABLE)
        .or_else(|| find(sys::VIR_DOMAIN_MEMORY_STAT_UNUSED))?;
    Some(total_kib.saturating_sub(free_kib) / 1024)
}

/// Compute normalized guest CPU utilization (`0.0..=100.0`) across `elapsed` wall time.
///
/// Returns `None` when `elapsed` is zero or when `next_cpu_ns < prev_cpu_ns` (the guest
/// counter reset after a reboot or restart).
pub fn cpu_pct(prev_cpu_ns: u64, next_cpu_ns: u64, elapsed: Duration, vcpus: u32) -> Option<f32> {
    let delta_cpu = next_cpu_ns.checked_sub(prev_cpu_ns)?;
    let wall_ns = elapsed.as_nanos() as f64;
    if wall_ns <= 0.0 {
        return None;
    }
    let denom = wall_ns * f64::from(vcpus.max(1));
    Some(((delta_cpu as f64) / denom * 100.0).clamp(0.0, 100.0) as f32)
}

/// Collect a [`DomainSample`] for every active domain owned by this labd instance.
pub(crate) fn collect_blocking(
    inner: &Inner,
    conn: &Connect,
) -> LabResult<HashMap<String, DomainSample>> {
    let doms = conn
        .list_all_domains(sys::VIR_CONNECT_LIST_DOMAINS_ACTIVE)
        .map_err(|e| from_virt(&e, "list active machines for stats"))?;
    let mut out = HashMap::with_capacity(doms.len());
    for dom in doms {
        let Ok(name) = dom.name() else { continue };
        if !matches!(class_of(inner, &dom, &name), Ok(DomainClass::Ours)) {
            continue;
        }
        let info = match dom.info() {
            Ok(i) => i,
            Err(e) => {
                tracing::debug!(%name, error = %e, "skipping domain info for stats");
                continue;
            }
        };
        let mem_stats = dom.memory_stats(0).unwrap_or_default();
        out.insert(
            name,
            DomainSample {
                cpu_time_ns: info.cpu_time,
                vcpus: info.nr_virt_cpu,
                memory_used_mib: memory_used_mib(info.max_mem, &mem_stats),
                memory_total_mib: info.max_mem / 1024,
            },
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(tag: u32, val: u64) -> MemoryStat {
        MemoryStat { tag, val }
    }

    #[test]
    fn memory_prefers_usable_over_unused() {
        let total_kib = 4 * 1024 * 1024; // 4096 MiB
        let stats = vec![
            stat(sys::VIR_DOMAIN_MEMORY_STAT_UNUSED, 1024 * 1024), // 1024 MiB unused
            stat(sys::VIR_DOMAIN_MEMORY_STAT_USABLE, 2560 * 1024), // 2560 MiB usable (incl. cache)
            stat(sys::VIR_DOMAIN_MEMORY_STAT_RSS, 3000 * 1024),
        ];
        // 4096 - 2560 = 1536 MiB used
        assert_eq!(memory_used_mib(total_kib, &stats), Some(1536));
    }

    #[test]
    fn memory_falls_back_to_unused() {
        let total_kib = 4 * 1024 * 1024; // 4096 MiB
        let stats = vec![
            stat(sys::VIR_DOMAIN_MEMORY_STAT_ACTUAL_BALLOON, total_kib),
            stat(sys::VIR_DOMAIN_MEMORY_STAT_UNUSED, 1024 * 1024), // 1024 MiB unused
        ];
        // 4096 - 1024 = 3072 MiB used
        assert_eq!(memory_used_mib(total_kib, &stats), Some(3072));
    }

    #[test]
    fn memory_none_when_guest_reports_neither_tag() {
        let total_kib = 4 * 1024 * 1024;
        let stats = vec![
            stat(sys::VIR_DOMAIN_MEMORY_STAT_ACTUAL_BALLOON, total_kib),
            stat(sys::VIR_DOMAIN_MEMORY_STAT_RSS, 2000 * 1024),
        ];
        assert_eq!(memory_used_mib(total_kib, &stats), None);
        assert_eq!(memory_used_mib(total_kib, &[]), None);
    }

    #[test]
    fn memory_saturates_if_usable_exceeds_total() {
        let total_kib = 2048 * 1024;
        let stats = vec![stat(sys::VIR_DOMAIN_MEMORY_STAT_USABLE, 3000 * 1024)];
        assert_eq!(memory_used_mib(total_kib, &stats), Some(0));
    }

    #[test]
    fn cpu_pct_normalizes_by_vcpus() {
        // 1 full core busy for 10s on a 2-vCPU VM = 50.0%
        let pct = cpu_pct(1_000_000_000, 11_000_000_000, Duration::from_secs(10), 2).unwrap();
        assert!((pct - 50.0).abs() < 1e-4, "{pct}");

        // 0 delta = 0.0%
        let pct = cpu_pct(5_000_000_000, 5_000_000_000, Duration::from_secs(15), 4).unwrap();
        assert_eq!(pct, 0.0);

        // Clamped to 100.0% even if hypervisor burst slightly exceeds wall * vcpus
        let pct = cpu_pct(0, 25_000_000_000, Duration::from_secs(10), 2).unwrap();
        assert_eq!(pct, 100.0);

        // Zero vcpus treated as 1 (never NaN/Inf)
        let pct = cpu_pct(0, 5_000_000_000, Duration::from_secs(10), 0).unwrap();
        assert!((pct - 50.0).abs() < 1e-4, "{pct}");
    }

    #[test]
    fn cpu_pct_handles_counter_reset_and_zero_elapsed() {
        // Counter went backwards (VM rebooted): returns None to reset baseline.
        assert_eq!(
            cpu_pct(10_000_000_000, 2_000_000_000, Duration::from_secs(15), 2),
            None
        );
        // Zero elapsed time: returns None (avoid division by zero).
        assert_eq!(cpu_pct(0, 1_000_000_000, Duration::ZERO, 2), None);
    }
}
