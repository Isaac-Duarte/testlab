//! Pure guest CPU and resource statistics helpers.

use std::time::Duration;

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

#[cfg(test)]
mod tests {
    use super::*;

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
