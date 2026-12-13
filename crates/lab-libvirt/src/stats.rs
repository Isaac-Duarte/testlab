//! Live CPU and memory statistics for running libvirt domains.

use std::collections::HashMap;

pub use lab_core::stats::cpu_pct;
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
        let disk_used_bytes = crate::host_metrics::dir_disk_used_bytes(&inner.machine_dir(&name));
        out.insert(
            name,
            DomainSample {
                cpu_time_ns: info.cpu_time,
                vcpus: info.nr_virt_cpu,
                memory_used_mib: memory_used_mib(info.max_mem, &mem_stats),
                memory_total_mib: info.max_mem / 1024,
                disk_used_bytes,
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
}
