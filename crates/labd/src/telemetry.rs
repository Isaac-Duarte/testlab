//! Bounded in-memory telemetry ring buffers for compute nodes and running machines, plus
//! a pure Prometheus / `OpenMetrics` text-format exporter (`GET /metrics`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::RwLock;

use lab_core::{
    LabResult, Machine, MachineMetricsHistory, MachineMetricsPoint, MachineState, MachineStats,
    NodeCapacity, NodeInfo, NodeMetricsHistory, NodeMetricsPoint, NodeStatus, NodeTransportStats,
    NodeVersionStatus, OsFamily, ProviderKind,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db;
use crate::state::{AppState, MAX_CONSOLE_WS};

/// Maximum samples retained per compute node (~2.5 hours at 25s heartbeat cadence) and per
/// machine (~1.5 hours at 15s stats sampling cadence).
pub const MAX_TELEMETRY_POINTS: usize = 360;

const BYTES_PER_MIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// Bounded per-node and per-machine time-series ring buffers stored in memory on `labd`.
#[derive(Default)]
pub struct TelemetryStore {
    nodes: RwLock<HashMap<String, VecDeque<NodeMetricsPoint>>>,
    machines: RwLock<HashMap<Uuid, VecDeque<MachineMetricsPoint>>>,
}

impl TelemetryStore {
    /// Create an empty [`TelemetryStore`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new telemetry point for `node_id` at the current UTC timestamp.
    pub fn record_node(
        &self,
        node_id: &str,
        cap: &NodeCapacity,
        transport: Option<&NodeTransportStats>,
    ) {
        self.record_node_at(node_id, cap, transport, OffsetDateTime::now_utc());
    }

    /// Record a new telemetry point for `node_id` at an explicit UTC timestamp `ts`.
    pub fn record_node_at(
        &self,
        node_id: &str,
        cap: &NodeCapacity,
        transport: Option<&NodeTransportStats>,
        ts: OffsetDateTime,
    ) {
        let point = NodeMetricsPoint {
            ts,
            cpu_usage_pct: cap.cpu_usage_pct,
            load_avg_1m: cap.load_avg_1m,
            memory_used_mib: cap
                .memory_total_mib
                .saturating_sub(cap.memory_available_mib),
            memory_total_mib: cap.memory_total_mib,
            disk_used_gib: cap.disk_total_gib.saturating_sub(cap.disk_free_gib),
            disk_total_gib: cap.disk_total_gib,
            disk_read_bytes_per_sec: cap.disk_read_bytes_per_sec,
            disk_write_bytes_per_sec: cap.disk_write_bytes_per_sec,
            net_rx_bytes_per_sec: cap.net_rx_bytes_per_sec,
            net_tx_bytes_per_sec: cap.net_tx_bytes_per_sec,
            running_vms: cap.running_vms,
            ws_rtt_ms: transport.and_then(|t| t.ws_rtt_ms),
        };
        let mut guard = crate::write_unpoison(&self.nodes);
        let ring = guard
            .entry(node_id.to_owned())
            .or_insert_with(|| VecDeque::with_capacity(MAX_TELEMETRY_POINTS));
        if ring.len() >= MAX_TELEMETRY_POINTS {
            ring.pop_front();
        }
        ring.push_back(point);
    }

    /// Return up to `limit` most recent chronological telemetry points for `node_id` (oldest first).
    #[must_use]
    pub fn node_history(&self, node_id: &str, limit: Option<usize>) -> NodeMetricsHistory {
        let take = limit
            .unwrap_or(MAX_TELEMETRY_POINTS)
            .clamp(1, MAX_TELEMETRY_POINTS);
        let guard = crate::read_unpoison(&self.nodes);
        let points = guard
            .get(node_id)
            .map(|ring| {
                let skip = ring.len().saturating_sub(take);
                ring.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default();
        NodeMetricsHistory {
            node_id: node_id.to_owned(),
            points,
        }
    }

    /// Record a new live resource point for `machine_id` at the current UTC timestamp.
    pub fn record_machine(&self, machine_id: Uuid, stats: &MachineStats) {
        self.record_machine_at(machine_id, stats, OffsetDateTime::now_utc());
    }

    /// Record a new live resource point for `machine_id` at an explicit UTC timestamp `ts`.
    pub fn record_machine_at(&self, machine_id: Uuid, stats: &MachineStats, ts: OffsetDateTime) {
        let point = MachineMetricsPoint {
            ts,
            cpu_pct: stats.cpu_pct,
            memory_used_mib: stats.memory_used_mib,
            memory_total_mib: stats.memory_total_mib,
            disk_used_bytes: stats.disk_used_bytes,
        };
        let mut guard = crate::write_unpoison(&self.machines);
        let ring = guard
            .entry(machine_id)
            .or_insert_with(|| VecDeque::with_capacity(MAX_TELEMETRY_POINTS));
        if ring.len() >= MAX_TELEMETRY_POINTS {
            ring.pop_front();
        }
        ring.push_back(point);
    }

    /// Return up to `limit` most recent chronological telemetry points for `machine_id` (oldest first).
    #[must_use]
    pub fn machine_history(&self, machine_id: Uuid, limit: Option<usize>) -> MachineMetricsHistory {
        let take = limit
            .unwrap_or(MAX_TELEMETRY_POINTS)
            .clamp(1, MAX_TELEMETRY_POINTS);
        let guard = crate::read_unpoison(&self.machines);
        let points = guard
            .get(&machine_id)
            .map(|ring| {
                let skip = ring.len().saturating_sub(take);
                ring.iter().skip(skip).cloned().collect()
            })
            .unwrap_or_default();
        MachineMetricsHistory { machine_id, points }
    }

    /// Drop buffered telemetry for a deleted compute node.
    pub fn remove_node(&self, node_id: &str) {
        crate::write_unpoison(&self.nodes).remove(node_id);
    }

    /// Retain only compute nodes present in `keep`.
    pub fn retain_nodes(&self, keep: &HashSet<String>) {
        crate::write_unpoison(&self.nodes).retain(|id, _| keep.contains(id));
    }

    /// Drop buffered telemetry for a deleted machine.
    pub fn remove_machine(&self, machine_id: Uuid) {
        crate::write_unpoison(&self.machines).remove(&machine_id);
    }

    /// Retain only machines present in `keep`.
    pub fn retain_machines(&self, keep: &HashSet<Uuid>) {
        crate::write_unpoison(&self.machines).retain(|id, _| keep.contains(id));
    }
}

/// Escape a Prometheus label value per the Prometheus text exposition format.
#[must_use]
pub fn escape_prom_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

const fn provider_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Libvirt => "libvirt",
        ProviderKind::Container => "container",
        ProviderKind::Tart => "tart",
    }
}

const fn state_label(state: MachineState) -> &'static str {
    match state {
        MachineState::Creating => "creating",
        MachineState::Stopped => "stopped",
        MachineState::Starting => "starting",
        MachineState::Running => "running",
        MachineState::Paused => "paused",
        MachineState::Hibernated => "hibernated",
        MachineState::Stopping => "stopping",
        MachineState::Deleting => "deleting",
        MachineState::Error => "error",
        MachineState::Unknown => "unknown",
        MachineState::Archived => "archived",
    }
}

const fn os_label(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "windows",
        OsFamily::Linux => "linux",
        OsFamily::MacOs => "mac_os",
    }
}

const fn version_status_label(status: NodeVersionStatus) -> &'static str {
    match status {
        NodeVersionStatus::UpToDate => "up_to_date",
        NodeVersionStatus::UpdateAvailable => "update_available",
        NodeVersionStatus::Incompatible => "incompatible",
    }
}

/// Additional DB-backed node update counters and rollout state rendered by [`render_prometheus`].
#[derive(Debug, Default)]
pub struct NodeUpdateMetricsSnapshot {
    /// `(node_id, outcome, total_count)` tuples from `node_updates`.
    pub outcome_counts: Vec<(String, String, u64)>,
    /// Whether the active fleet rollout is currently paused (`1` or `0`).
    pub rollout_paused: bool,
}

/// Render all Testlab metrics in Prometheus text exposition format (`0.0.4`) from live controller state.
pub async fn render_prometheus(st: &AppState) -> LabResult<String> {
    let nodes = st.nodes.all_node_infos();
    let mut machines: Vec<Machine> = db::list_machines_with_nodes(&st.db)
        .await?
        .into_iter()
        .map(|mw| {
            let mut m = mw.machine;
            if m.node_id.is_empty() {
                m.node_id = mw.node_id;
            }
            if m.state == MachineState::Running {
                m.stats = st.lifecycle.stats_for(m.id);
            }
            m
        })
        .collect();
    machines.sort_by_key(|a| a.id);

    let active_jobs = st.jobs.active_count();
    let active_consoles = MAX_CONSOLE_WS.saturating_sub(st.ws_concurrency.available_permits());
    let update_metrics = NodeUpdateMetricsSnapshot {
        outcome_counts: db::count_node_updates_by_outcome(&st.db)
            .await
            .unwrap_or_default(),
        rollout_paused: db::is_active_rollout_paused(&st.db).await.unwrap_or(false),
    };
    Ok(render_prometheus_snapshot_with_updates(
        &nodes,
        &machines,
        active_jobs,
        active_consoles,
        &update_metrics,
    ))
}

/// Pure Prometheus text exposition renderer used by unit tests (with empty update history).
#[must_use]
pub fn render_prometheus_snapshot(
    nodes: &[NodeInfo],
    machines: &[Machine],
    active_jobs: usize,
    active_consoles: usize,
) -> String {
    render_prometheus_snapshot_with_updates(
        nodes,
        machines,
        active_jobs,
        active_consoles,
        &NodeUpdateMetricsSnapshot::default(),
    )
}

/// Pure Prometheus text exposition renderer including worker node update metrics.
#[must_use]
pub fn render_prometheus_snapshot_with_updates(
    nodes: &[NodeInfo],
    machines: &[Machine],
    active_jobs: usize,
    active_consoles: usize,
    updates: &NodeUpdateMetricsSnapshot,
) -> String {
    let mut out = String::with_capacity(4096);

    // 1. Fleet node inventory & health.
    let _ = writeln!(
        out,
        "# HELP testlab_nodes_total Total registered compute nodes."
    );
    let _ = writeln!(out, "# TYPE testlab_nodes_total gauge");
    let _ = writeln!(out, "testlab_nodes_total {}", nodes.len());

    let _ = writeln!(
        out,
        "# HELP testlab_node_online Whether a compute node is currently online (1) or offline (0)."
    );
    let _ = writeln!(out, "# TYPE testlab_node_online gauge");
    for n in nodes {
        let node = escape_prom_label(&n.id);
        let provider = provider_label(n.provider);
        let online = u8::from(n.status == NodeStatus::Online);
        let _ = writeln!(
            out,
            "testlab_node_online{{node=\"{node}\",provider=\"{provider}\"}} {online}"
        );
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_cpu_usage_percent Current host CPU utilization percentage on a compute node."
    );
    let _ = writeln!(out, "# TYPE testlab_node_cpu_usage_percent gauge");
    for n in nodes {
        if let Some(cpu) = n
            .capacity
            .as_ref()
            .and_then(|c| c.cpu_usage_pct)
            .filter(|v| v.is_finite())
        {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_cpu_usage_percent{{node=\"{node}\"}} {cpu:.2}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_load_avg_1m Host 1-minute load average on a compute node."
    );
    let _ = writeln!(out, "# TYPE testlab_node_load_avg_1m gauge");
    for n in nodes {
        if let Some(load) = n
            .capacity
            .as_ref()
            .and_then(|c| c.load_avg_1m)
            .filter(|v| v.is_finite())
        {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(out, "testlab_node_load_avg_1m{{node=\"{node}\"}} {load:.2}");
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_memory_total_bytes Total physical RAM on a compute node in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_node_memory_total_bytes gauge");
    for n in nodes {
        if let Some(cap) = &n.capacity {
            let node = escape_prom_label(&n.id);
            let bytes = cap.memory_total_mib.saturating_mul(BYTES_PER_MIB);
            let _ = writeln!(
                out,
                "testlab_node_memory_total_bytes{{node=\"{node}\"}} {bytes}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_memory_available_bytes Available physical RAM on a compute node in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_node_memory_available_bytes gauge");
    for n in nodes {
        if let Some(cap) = &n.capacity {
            let node = escape_prom_label(&n.id);
            let bytes = cap.memory_available_mib.saturating_mul(BYTES_PER_MIB);
            let _ = writeln!(
                out,
                "testlab_node_memory_available_bytes{{node=\"{node}\"}} {bytes}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_disk_total_bytes Total VM storage filesystem capacity on a compute node in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_node_disk_total_bytes gauge");
    for n in nodes {
        if let Some(cap) = &n.capacity {
            let node = escape_prom_label(&n.id);
            let bytes = cap.disk_total_gib.saturating_mul(BYTES_PER_GIB);
            let _ = writeln!(
                out,
                "testlab_node_disk_total_bytes{{node=\"{node}\"}} {bytes}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_disk_free_bytes Free VM storage filesystem space on a compute node in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_node_disk_free_bytes gauge");
    for n in nodes {
        if let Some(cap) = &n.capacity {
            let node = escape_prom_label(&n.id);
            let bytes = cap.disk_free_gib.saturating_mul(BYTES_PER_GIB);
            let _ = writeln!(
                out,
                "testlab_node_disk_free_bytes{{node=\"{node}\"}} {bytes}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_disk_read_bytes_per_sec Aggregate host disk read throughput in bytes per second."
    );
    let _ = writeln!(out, "# TYPE testlab_node_disk_read_bytes_per_sec gauge");
    for n in nodes {
        if let Some(bps) = n.capacity.as_ref().and_then(|c| c.disk_read_bytes_per_sec) {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_disk_read_bytes_per_sec{{node=\"{node}\"}} {bps}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_disk_write_bytes_per_sec Aggregate host disk write throughput in bytes per second."
    );
    let _ = writeln!(out, "# TYPE testlab_node_disk_write_bytes_per_sec gauge");
    for n in nodes {
        if let Some(bps) = n.capacity.as_ref().and_then(|c| c.disk_write_bytes_per_sec) {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_disk_write_bytes_per_sec{{node=\"{node}\"}} {bps}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_net_rx_bytes_per_sec Aggregate host network receive throughput in bytes per second."
    );
    let _ = writeln!(out, "# TYPE testlab_node_net_rx_bytes_per_sec gauge");
    for n in nodes {
        if let Some(bps) = n.capacity.as_ref().and_then(|c| c.net_rx_bytes_per_sec) {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_net_rx_bytes_per_sec{{node=\"{node}\"}} {bps}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_net_tx_bytes_per_sec Aggregate host network transmit throughput in bytes per second."
    );
    let _ = writeln!(out, "# TYPE testlab_node_net_tx_bytes_per_sec gauge");
    for n in nodes {
        if let Some(bps) = n.capacity.as_ref().and_then(|c| c.net_tx_bytes_per_sec) {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_net_tx_bytes_per_sec{{node=\"{node}\"}} {bps}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_ws_rtt_ms WebSocket ping/pong round-trip latency to a compute node in milliseconds."
    );
    let _ = writeln!(out, "# TYPE testlab_node_ws_rtt_ms gauge");
    for n in nodes {
        if let Some(rtt) = n.transport.as_ref().and_then(|t| t.ws_rtt_ms) {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(out, "testlab_node_ws_rtt_ms{{node=\"{node}\"}} {rtt}");
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_running_vms Number of running VMs observed on a compute node."
    );
    let _ = writeln!(out, "# TYPE testlab_node_running_vms gauge");
    for n in nodes {
        if let Some(cap) = &n.capacity {
            let node = escape_prom_label(&n.id);
            let _ = writeln!(
                out,
                "testlab_node_running_vms{{node=\"{node}\"}} {}",
                cap.running_vms
            );
        }
    }

    // 2. Machine inventory & live stats.
    let mut grouped: BTreeMap<(&'static str, &'static str, &str), u64> = BTreeMap::new();
    for m in machines {
        *grouped
            .entry((state_label(m.state), os_label(m.os), m.node_id.as_str()))
            .or_insert(0) += 1;
    }
    let _ = writeln!(
        out,
        "# HELP testlab_machines_total Total machines grouped by state, OS family, and node."
    );
    let _ = writeln!(out, "# TYPE testlab_machines_total gauge");
    for ((state, os, node_id), count) in grouped {
        let node = escape_prom_label(node_id);
        let _ = writeln!(
            out,
            "testlab_machines_total{{state=\"{state}\",os=\"{os}\",node=\"{node}\"}} {count}"
        );
    }

    let _ = writeln!(
        out,
        "# HELP testlab_machine_cpu_percent Live guest CPU utilization percentage normalized to allocated vCPUs."
    );
    let _ = writeln!(out, "# TYPE testlab_machine_cpu_percent gauge");
    for m in machines {
        if let Some(stats) = &m.stats
            && stats.cpu_pct.is_finite()
        {
            let name = escape_prom_label(&m.name);
            let node = escape_prom_label(&m.node_id);
            let _ = writeln!(
                out,
                "testlab_machine_cpu_percent{{machine_id=\"{}\",name=\"{name}\",node=\"{node}\"}} {:.2}",
                m.id, stats.cpu_pct
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_machine_memory_used_bytes Live guest RAM used by a running machine in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_machine_memory_used_bytes gauge");
    for m in machines {
        if let Some(mib) = m.stats.as_ref().and_then(|s| s.memory_used_mib) {
            let name = escape_prom_label(&m.name);
            let node = escape_prom_label(&m.node_id);
            let bytes = mib.saturating_mul(BYTES_PER_MIB);
            let _ = writeln!(
                out,
                "testlab_machine_memory_used_bytes{{machine_id=\"{}\",name=\"{name}\",node=\"{node}\"}} {bytes}",
                m.id
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP testlab_machine_disk_used_bytes Host disk space used by a machine's own disks in bytes."
    );
    let _ = writeln!(out, "# TYPE testlab_machine_disk_used_bytes gauge");
    for m in machines {
        let disk_bytes = m
            .stats
            .as_ref()
            .and_then(|s| s.disk_used_bytes)
            .or_else(|| {
                m.disk_used_gib
                    .filter(|g| g.is_finite() && *g >= 0.0)
                    .map(|g| (g * BYTES_PER_GIB as f64) as u64)
            });
        if let Some(bytes) = disk_bytes {
            let name = escape_prom_label(&m.name);
            let node = escape_prom_label(&m.node_id);
            let _ = writeln!(
                out,
                "testlab_machine_disk_used_bytes{{machine_id=\"{}\",name=\"{name}\",node=\"{node}\"}} {bytes}",
                m.id
            );
        }
    }

    // 3. Control-plane concurrency gauges.
    let _ = writeln!(
        out,
        "# HELP testlab_jobs_active Number of currently queued or running background jobs."
    );
    let _ = writeln!(out, "# TYPE testlab_jobs_active gauge");
    let _ = writeln!(out, "testlab_jobs_active {active_jobs}");

    let _ = writeln!(
        out,
        "# HELP testlab_consoles_active Number of currently open browser console WebSocket sessions."
    );
    let _ = writeln!(out, "# TYPE testlab_consoles_active gauge");
    let _ = writeln!(out, "testlab_consoles_active {active_consoles}");

    // 4. Worker node versions, active updates, historical outcomes, and rollout circuit breaker.
    let _ = writeln!(
        out,
        "# HELP testlab_node_version_info Compute node binary version and compatibility status."
    );
    let _ = writeln!(out, "# TYPE testlab_node_version_info gauge");
    for n in nodes {
        let node = escape_prom_label(&n.id);
        let version = escape_prom_label(n.version.as_deref().unwrap_or("unknown"));
        let status = version_status_label(n.version_status);
        let _ = writeln!(
            out,
            "testlab_node_version_info{{node=\"{node}\",version=\"{version}\",version_status=\"{status}\"}} 1"
        );
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_update_in_progress Whether a worker node update is currently in progress (1) or idle (0)."
    );
    let _ = writeln!(out, "# TYPE testlab_node_update_in_progress gauge");
    for n in nodes {
        let node = escape_prom_label(&n.id);
        let active = u8::from(
            n.update_state
                .is_some_and(lab_core::NodeUpdateState::is_active),
        );
        let _ = writeln!(
            out,
            "testlab_node_update_in_progress{{node=\"{node}\"}} {active}"
        );
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_updates_total Total completed worker node updates grouped by node and outcome."
    );
    let _ = writeln!(out, "# TYPE testlab_node_updates_total counter");
    for (node_id, outcome, count) in &updates.outcome_counts {
        let node = escape_prom_label(node_id);
        let outcome = escape_prom_label(outcome);
        let _ = writeln!(
            out,
            "testlab_node_updates_total{{node=\"{node}\",outcome=\"{outcome}\"}} {count}"
        );
    }

    let _ = writeln!(
        out,
        "# HELP testlab_node_rollout_paused Whether an active fleet node update rollout is currently paused (1) or not (0)."
    );
    let _ = writeln!(out, "# TYPE testlab_node_rollout_paused gauge");
    let _ = writeln!(
        out,
        "testlab_node_rollout_paused {}",
        u8::from(updates.rollout_paused)
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{NetworkCondition, NodeCapabilities, NodeVersionStatus, Resources};

    #[test]
    fn telemetry_store_bounds_ring_buffers_and_honors_limits_and_pruning() {
        let store = TelemetryStore::new();
        let base = OffsetDateTime::UNIX_EPOCH;
        for i in 0..(MAX_TELEMETRY_POINTS + 15) {
            let cap = NodeCapacity {
                hostname: "kvm-1".into(),
                memory_total_mib: 65_536,
                memory_available_mib: 32_768,
                disk_total_gib: 1000,
                disk_free_gib: 600,
                cpu_threads: 16,
                running_vms: i as u32,
                cpu_usage_pct: Some(i as f32),
                ..NodeCapacity::default()
            };
            let transport = NodeTransportStats {
                ws_rtt_ms: Some(i as u64),
                ..NodeTransportStats::default()
            };
            store.record_node_at(
                "kvm-1",
                &cap,
                Some(&transport),
                base + time::Duration::seconds(i as i64),
            );
        }

        let full = store.node_history("kvm-1", None);
        assert_eq!(full.node_id, "kvm-1");
        assert_eq!(full.points.len(), MAX_TELEMETRY_POINTS);
        assert_eq!(full.points.first().unwrap().running_vms, 15);
        assert_eq!(
            full.points.last().unwrap().running_vms,
            (MAX_TELEMETRY_POINTS + 14) as u32
        );
        assert_eq!(full.points.first().unwrap().memory_used_mib, 32_768);
        assert_eq!(full.points.first().unwrap().disk_used_gib, 400);

        let last_5 = store.node_history("kvm-1", Some(5));
        assert_eq!(last_5.points.len(), 5);
        assert_eq!(
            last_5.points.first().unwrap().running_vms,
            (MAX_TELEMETRY_POINTS + 10) as u32
        );

        let mid = Uuid::new_v4();
        for i in 0..10u64 {
            store.record_machine_at(
                mid,
                &MachineStats {
                    cpu_pct: i as f32 * 5.0,
                    memory_used_mib: Some(1024 + i),
                    memory_total_mib: 4096,
                    disk_used_bytes: Some(1_000_000 + i),
                },
                base + time::Duration::seconds(i as i64),
            );
        }
        let m_hist = store.machine_history(mid, Some(3));
        assert_eq!(m_hist.machine_id, mid);
        assert_eq!(m_hist.points.len(), 3);
        assert_eq!(m_hist.points[0].memory_used_mib, Some(1031));
        assert_eq!(m_hist.points[2].disk_used_bytes, Some(1_000_009));

        store.remove_machine(mid);
        assert!(store.machine_history(mid, None).points.is_empty());
        store.remove_node("kvm-1");
        assert!(store.node_history("kvm-1", None).points.is_empty());
    }

    #[test]
    fn prometheus_exporter_formats_all_metrics_and_escapes_labels() {
        let node = NodeInfo {
            id: "kvm-\"main\"".into(),
            name: "KVM Main".into(),
            provider: ProviderKind::Libvirt,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Linux],
            status: NodeStatus::Online,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 4096,
            max_vms: None,
            labels: vec![],
            capabilities: NodeCapabilities::default(),
            version: Some("0.1.0".into()),
            version_status: NodeVersionStatus::UpToDate,
            last_seen_at: Some(OffsetDateTime::UNIX_EPOCH),
            capacity: Some(NodeCapacity {
                hostname: "kvm-1".into(),
                memory_total_mib: 16_384,
                memory_available_mib: 8_192,
                disk_total_gib: 500,
                disk_free_gib: 200,
                cpu_threads: 8,
                running_vms: 2,
                cpu_usage_pct: Some(33.5),
                load_avg_1m: Some(1.25),
                disk_read_bytes_per_sec: Some(1000),
                disk_write_bytes_per_sec: Some(2000),
                net_rx_bytes_per_sec: Some(3000),
                net_tx_bytes_per_sec: Some(4000),
                ..NodeCapacity::default()
            }),
            transport: Some(NodeTransportStats {
                ws_rtt_ms: Some(9),
                connected_since: Some(OffsetDateTime::UNIX_EPOCH),
                reconnect_count: 0,
                active_streams: 1,
            }),
            update_policy: lab_core::NodeUpdateOverride::Inherit,
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            update_hold_reason: None,
            update_state: None,
            target_version: None,
            active_update_job_id: None,
            last_update_at: None,
            last_update_error: None,
        };

        let mid = Uuid::nil();
        let machine = Machine {
            id: mid,
            name: "win-11".into(),
            owner_id: Uuid::nil(),
            owner_login: "alice@example.com".into(),
            os: OsFamily::Windows,
            os_variant: "win11-24h2".into(),
            provider: ProviderKind::Libvirt,
            node_id: node.id.clone(),
            node_name: node.name.clone(),
            backend_ref: "tl-win-11".into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 80,
            },
            packs: vec![],
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: OffsetDateTime::UNIX_EPOCH,
            disk_used_gib: None,
            archive: None,
            network_condition: NetworkCondition::normal(),
            network_error: None,
            stats: Some(MachineStats {
                cpu_pct: 25.5,
                memory_used_mib: Some(4096),
                memory_total_mib: 8192,
                disk_used_bytes: Some(12_345_678),
            }),
            active_consoles: vec![],
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: vec![],
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        };

        let rendered = render_prometheus_snapshot(&[node], &[machine], 3, 2);
        assert!(rendered.contains("testlab_nodes_total 1\n"));
        assert!(
            rendered.contains(
                "testlab_node_online{node=\"kvm-\\\"main\\\"\",provider=\"libvirt\"} 1\n"
            )
        );
        assert!(
            rendered.contains("testlab_node_cpu_usage_percent{node=\"kvm-\\\"main\\\"\"} 33.50\n")
        );
        assert!(rendered.contains("testlab_node_load_avg_1m{node=\"kvm-\\\"main\\\"\"} 1.25\n"));
        assert!(
            rendered.contains(
                "testlab_node_memory_total_bytes{node=\"kvm-\\\"main\\\"\"} 17179869184\n"
            )
        );
        assert!(
            rendered
                .contains("testlab_node_disk_free_bytes{node=\"kvm-\\\"main\\\"\"} 214748364800\n")
        );
        assert!(
            rendered
                .contains("testlab_node_disk_read_bytes_per_sec{node=\"kvm-\\\"main\\\"\"} 1000\n")
        );
        assert!(
            rendered
                .contains("testlab_node_net_tx_bytes_per_sec{node=\"kvm-\\\"main\\\"\"} 4000\n")
        );
        assert!(rendered.contains("testlab_node_ws_rtt_ms{node=\"kvm-\\\"main\\\"\"} 9\n"));
        assert!(rendered.contains("testlab_node_running_vms{node=\"kvm-\\\"main\\\"\"} 2\n"));
        assert!(rendered.contains(
            "testlab_machines_total{state=\"running\",os=\"windows\",node=\"kvm-\\\"main\\\"\"} 1\n"
        ));
        assert!(rendered.contains("testlab_machine_cpu_percent{machine_id=\"00000000-0000-0000-0000-000000000000\",name=\"win-11\",node=\"kvm-\\\"main\\\"\"} 25.50\n"));
        assert!(rendered.contains("testlab_machine_memory_used_bytes{machine_id=\"00000000-0000-0000-0000-000000000000\",name=\"win-11\",node=\"kvm-\\\"main\\\"\"} 4294967296\n"));
        assert!(rendered.contains("testlab_machine_disk_used_bytes{machine_id=\"00000000-0000-0000-0000-000000000000\",name=\"win-11\",node=\"kvm-\\\"main\\\"\"} 12345678\n"));
        assert!(rendered.contains("testlab_jobs_active 3\n"));
        assert!(rendered.contains("testlab_consoles_active 2\n"));
    }
}
