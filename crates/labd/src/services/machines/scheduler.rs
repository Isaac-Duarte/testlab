//! Atomic multi-node scheduler and unified per-node admission control (§5.1–5.2).
//!
//! Callers hold `st.scheduler_lock` around `select_nodes(...)` + `insert_machine(state = Creating)`
//! so concurrent requests under PostgreSQL MVCC cannot race past capacity limits.

use std::sync::Arc;

use lab_core::{
    HostWifiAdapter, LabError, LabResult, MAX_MACOS_CONCURRENT_VMS, MachineState, NetworkCondition,
    NetworkMode, NodeVersionStatus, OsFamily, Provider, ProviderKind, Resources,
};
use uuid::Uuid;

use super::admission::{batch_capacity_error, is_active};
use crate::capacity::gib;
use crate::db;
use crate::providers::NodeHandle;
use crate::state::AppState;

/// Minimum free disk space (GiB) required on a macOS Tart node before creating or starting a VM.
pub const TART_MIN_DISK_FREE_GIB: u64 = 20;

/// Minimum free disk space (GiB) safety margin on a KVM node beyond overlay/uncached golden size.
const KVM_MIN_DISK_MARGIN_GIB: u64 = 2;

/// Primary score boost awarded when a candidate node already has the requested image cached.
const CACHED_IMAGE_SCORE_BOOST: f64 = 1000.0;
/// Penalty applied when a node is CPU-, load-, or I/O-saturated so new VMs avoid piling onto
/// pegged hosts even when that host has the image cached.
const SATURATED_NODE_PENALTY: f64 = 1500.0;
/// Host CPU utilization threshold (%) considered saturated.
const SATURATED_CPU_PCT: f64 = 85.0;
/// Host 1-minute load average per logical CPU thread considered saturated.
const SATURATED_LOAD_PER_THREAD: f64 = 1.5;
/// Host I/O pressure (`avg10` %) considered saturated.
const SATURATED_IO_PRESSURE_PCT: f64 = 50.0;

/// Compute the placement score penalty from live node CPU, load, and I/O telemetry.
///
/// Healthy nodes receive a small smooth penalty (`0.0..=1.2`) that blends naturally with free
/// RAM ratio while preserving cache affinity (`+1000.0`). Pegged/saturated hosts (`>= 85%` CPU,
/// `>= 1.5` load per thread, or `>= 50%` I/O pressure) incur [`SATURATED_NODE_PENALTY`] so the
/// scheduler steers new VMs onto healthy peers instead of piling onto an overloaded host.
#[must_use]
pub(crate) fn perf_penalty(
    cpu_usage_pct: Option<f32>,
    load_avg_1m: Option<f32>,
    cpu_threads: u32,
    io_pressure_pct: Option<f32>,
) -> f64 {
    let mut penalty = 0.0;
    let mut saturated = false;

    if let Some(cpu) = cpu_usage_pct.map(f64::from).filter(|v| v.is_finite()) {
        let clamped = cpu.clamp(0.0, 100.0);
        penalty += 0.50 * (clamped / 100.0);
        if clamped >= SATURATED_CPU_PCT {
            saturated = true;
        }
    }

    if let Some(load) = load_avg_1m.map(f64::from).filter(|v| v.is_finite()) {
        let ratio = (load.max(0.0) / f64::from(cpu_threads.max(1))).min(4.0);
        penalty += 0.35 * ratio.min(1.0);
        if ratio >= SATURATED_LOAD_PER_THREAD {
            saturated = true;
        }
    }

    if let Some(io) = io_pressure_pct.map(f64::from).filter(|v| v.is_finite()) {
        let clamped = io.clamp(0.0, 100.0);
        penalty += 0.35 * (clamped / 100.0);
        if clamped >= SATURATED_IO_PRESSURE_PCT {
            saturated = true;
        }
    }

    if saturated {
        penalty += SATURATED_NODE_PENALTY;
    }

    penalty
}

/// One machine's scheduled placement result.
#[derive(Clone)]
pub struct PlacedNode {
    pub node_id: String,
    pub node_name: String,
    pub kind: ProviderKind,
    pub provider: Arc<dyn Provider>,
    /// Reserved physical USB Wi-Fi adapter on `node_id` when `PlacementRequest.require_wifi` is set.
    pub wifi_adapter: Option<HostWifiAdapter>,
}

/// Inputs to the multi-node scheduler for placing `count` machines.
pub struct PlacementRequest<'a> {
    pub os: OsFamily,
    pub resources: &'a Resources,
    pub requested_node_id: Option<&'a str>,
    pub network_condition: &'a NetworkCondition,
    pub owner_id: Uuid,
    /// Candidate cache identifiers (golden SHA-256 hex digest and/or OCI image reference).
    pub image_cache_keys: Vec<String>,
    /// Approximate GiB needed on cache miss to pull the base golden image onto a KVM node.
    pub uncached_image_gib: u64,
    /// Required node placement labels (from request, image, and packs) that candidate nodes must all carry.
    pub required_node_labels: Vec<String>,
    /// When `true`, require and reserve a free physical USB Wi-Fi adapter on the target node.
    pub require_wifi: bool,
    pub count: u32,
}

/// Return required labels that `node_labels` does not satisfy (case-insensitive match).
#[must_use]
pub fn missing_node_labels(node_labels: &[String], required: &[String]) -> Vec<String> {
    required
        .iter()
        .filter(|req| !node_labels.iter().any(|l| l.eq_ignore_ascii_case(req)))
        .cloned()
        .collect()
}

/// Runtime capacity & accounting state for one candidate node during placement or admission.
struct NodeBudget {
    handle: Arc<NodeHandle>,
    has_reported_capacity: bool,
    mem_total_mib: u64,
    mem_avail_mib: u64,
    reserve_mib: u64,
    disk_free_gib: u64,
    cpu_threads: u32,
    cpu_usage_pct: Option<f32>,
    load_avg_1m: Option<f32>,
    io_pressure_pct: Option<f32>,
    running_vms: u32,
    effective_max_vms: Option<u32>,
    cached_images: Vec<String>,
    db_active_on_node: u32,
    db_pending_mib: u64,
    virtual_pending_mib: u64,
    virtual_pending_slots: u32,
    virtual_pending_disk_gib: u64,
    cache_warmed_in_batch: bool,
    free_wifi_adapters: Vec<HostWifiAdapter>,
}

impl NodeBudget {
    async fn load(
        st: &AppState,
        handle: Arc<NodeHandle>,
        all_machines: &[db::MachineWithNode],
        except: Option<Uuid>,
    ) -> LabResult<Self> {
        let mut db_active_on_node: u32 = 0;
        let mut db_pending_mib: u64 = 0;
        let mut leased_wifi_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for mw in all_machines {
            if mw.node_id != handle.id || Some(mw.machine.id) == except {
                continue;
            }
            if is_active(&mw.machine.state) {
                db_active_on_node = db_active_on_node.saturating_add(1);
            }
            if matches!(
                mw.machine.state,
                MachineState::Creating | MachineState::Starting
            ) {
                db_pending_mib = db_pending_mib.saturating_add(mw.machine.resources.memory_mib);
            }
            if !matches!(
                mw.machine.state,
                MachineState::Archived | MachineState::Deleting
            ) && let Some(att) = mw.machine.wifi.as_ref()
            {
                leased_wifi_ids.insert(att.adapter_id.clone());
            }
        }
        let discovered_wifi = crate::wifi::discovered_adapters_for_node(&handle).await;
        let free_wifi_adapters: Vec<HostWifiAdapter> = discovered_wifi
            .into_iter()
            .filter(|a| !leased_wifi_ids.contains(&a.id))
            .collect();

        if let Some(cap) = handle.capacity() {
            let reserve_mib = handle.memory_reserve_mib();
            let mut effective_max_vms = handle.max_vms();
            if handle.kind == ProviderKind::Tart {
                let cap_limit = if cap.max_vms == 0 {
                    MAX_MACOS_CONCURRENT_VMS
                } else {
                    cap.max_vms
                };
                effective_max_vms = Some(
                    effective_max_vms
                        .unwrap_or(cap_limit)
                        .min(MAX_MACOS_CONCURRENT_VMS),
                );
            } else if effective_max_vms.is_none() && cap.max_vms > 0 {
                effective_max_vms = Some(cap.max_vms);
            }
            Ok(Self {
                handle,
                has_reported_capacity: true,
                mem_total_mib: cap.memory_total_mib,
                mem_avail_mib: cap.memory_available_mib,
                reserve_mib,
                disk_free_gib: cap.disk_free_gib,
                cpu_threads: cap.cpu_threads,
                cpu_usage_pct: cap.cpu_usage_pct,
                load_avg_1m: cap.load_avg_1m,
                io_pressure_pct: cap.io_pressure_pct,
                running_vms: cap.running_vms,
                effective_max_vms,
                cached_images: cap.cached_images,
                db_active_on_node,
                db_pending_mib,
                virtual_pending_mib: 0,
                virtual_pending_slots: 0,
                virtual_pending_disk_gib: 0,
                cache_warmed_in_batch: false,
                free_wifi_adapters,
            })
        } else {
            // In-memory local FakeProvider fallback (dev / e2e / unit tests without NodeCapacity).
            let host_cap = crate::api::host::capacity_now(st).await?;
            let reserve_mib = handle
                .memory_reserve_mib()
                .max(host_cap.memory_reserved_mib);
            let effective_max_vms = handle.max_vms().map(|l| {
                if handle.kind == ProviderKind::Tart {
                    l.min(MAX_MACOS_CONCURRENT_VMS)
                } else {
                    l
                }
            });
            Ok(Self {
                handle,
                has_reported_capacity: false,
                mem_total_mib: host_cap.memory_total_mib,
                mem_avail_mib: host_cap.memory_available_mib,
                reserve_mib,
                disk_free_gib: host_cap.disk_free_gib,
                cpu_threads: host_cap.cpu_threads,
                cpu_usage_pct: None,
                load_avg_1m: None,
                io_pressure_pct: None,
                running_vms: 0,
                effective_max_vms,
                cached_images: Vec::new(),
                db_active_on_node,
                db_pending_mib,
                virtual_pending_mib: 0,
                virtual_pending_slots: 0,
                virtual_pending_disk_gib: 0,
                cache_warmed_in_batch: false,
                free_wifi_adapters,
            })
        }
    }

    fn has_cached_image(&self, cache_keys: &[String]) -> bool {
        self.cache_warmed_in_batch
            || cache_keys
                .iter()
                .any(|k| !k.is_empty() && self.cached_images.iter().any(|c| c == k))
    }

    fn usable_ram_mib(&self) -> u64 {
        self.mem_avail_mib
            .saturating_sub(self.reserve_mib)
            .saturating_sub(self.db_pending_mib)
            .saturating_sub(self.virtual_pending_mib)
    }

    fn min_disk_free_gib(&self, cache_keys: &[String], uncached_image_gib: u64) -> u64 {
        if self.handle.kind == ProviderKind::Tart {
            TART_MIN_DISK_FREE_GIB
        } else if !self.has_reported_capacity {
            // Local fake provider relies on controller Storage::require_space_as.
            0
        } else {
            let clone_gib = crate::storage::CLONE_NEED_BYTES.div_ceil(1 << 30);
            let miss_gib = if self.has_cached_image(cache_keys) {
                0
            } else {
                uncached_image_gib
            };
            clone_gib
                .saturating_add(KVM_MIN_DISK_MARGIN_GIB)
                .saturating_add(miss_gib)
        }
    }

    fn check_fit(&self, need_mib: u64, add_slots: u32, min_disk_gib: u64) -> Result<u64, LabError> {
        let name = self.handle.display_name();
        if let Some(limit) = self.effective_max_vms {
            let used_slots = self
                .db_active_on_node
                .max(self.running_vms)
                .saturating_add(self.virtual_pending_slots);
            if add_slots > 0 && used_slots.saturating_add(add_slots) > limit {
                return Err(LabError::Capacity {
                    message: format!(
                        "node '{name}' can run at most {limit} VM(s) at a time ({used_slots} already active)"
                    ),
                    hint: Some(if self.handle.kind == ProviderKind::Tart {
                        "Stop a running macOS machine first (Apple Silicon allows at most 2 concurrent macOS VMs)."
                            .into()
                    } else {
                        "Stop a running machine on this node or raise its max_vms limit.".into()
                    }),
                });
            }
        }

        let usable = self.usable_ram_mib();
        if usable < need_mib {
            let short = need_mib - usable;
            return Err(LabError::Capacity {
                message: format!(
                    "node '{name}' can't fit {} of RAM right now (only {} free after the {} reserved)",
                    gib(need_mib),
                    gib(usable),
                    gib(self.reserve_mib),
                ),
                hint: Some(format!(
                    "Free at least {} of RAM: stop a running machine you don't need, or pick a smaller size.",
                    gib(short)
                )),
            });
        }

        let avail_disk = self
            .disk_free_gib
            .saturating_sub(self.virtual_pending_disk_gib);
        if min_disk_gib > 0 && avail_disk < min_disk_gib {
            return Err(LabError::Capacity {
                message: format!(
                    "node '{name}' only has {avail_disk} GiB of free disk space (needs at least {min_disk_gib} GiB)"
                ),
                hint: Some(
                    "Free disk space on the compute node or delete unused machines/snapshots."
                        .into(),
                ),
            });
        }

        Ok(usable)
    }

    fn score(&self, usable_mib: u64, cache_keys: &[String]) -> f64 {
        let cache_bonus = if self.has_cached_image(cache_keys) {
            CACHED_IMAGE_SCORE_BOOST
        } else {
            0.0
        };
        let ram_ratio = usable_mib as f64 / self.mem_total_mib.max(1) as f64;
        let load_penalty = perf_penalty(
            self.cpu_usage_pct,
            self.load_avg_1m,
            self.cpu_threads,
            self.io_pressure_pct,
        );
        cache_bonus + ram_ratio - load_penalty
    }

    fn commit_virtual(&mut self, need_mib: u64, add_slots: u32, disk_gib: u64) {
        self.virtual_pending_mib = self.virtual_pending_mib.saturating_add(need_mib);
        self.virtual_pending_slots = self.virtual_pending_slots.saturating_add(add_slots);
        self.virtual_pending_disk_gib = self.virtual_pending_disk_gib.saturating_add(disk_gib);
        self.cache_warmed_in_batch = true;
    }

    fn to_placed(&self, wifi_adapter: Option<HostWifiAdapter>) -> PlacedNode {
        PlacedNode {
            node_id: self.handle.id.clone(),
            node_name: self.handle.display_name(),
            kind: self.handle.kind,
            provider: self.handle.provider(),
            wifi_adapter,
        }
    }
}

/// Compute the isolated group key for a [`NetworkCondition`] + owner, if `mode == Isolated`.
pub fn isolated_group_key(c: &NetworkCondition, owner_id: Uuid) -> Option<String> {
    (c.mode == NetworkMode::Isolated).then(|| match &c.group {
        Some(g) => format!("group:{}", g.to_ascii_lowercase()),
        None => format!("owner:{owner_id}"),
    })
}

/// Find the node currently hosting any non-archived machine in isolated group `group_key`.
pub fn find_isolated_group_node(
    all_machines: &[db::MachineWithNode],
    group_key: &str,
    except_machine: Option<Uuid>,
) -> Option<(String, String)> {
    all_machines.iter().find_map(|mw| {
        if Some(mw.machine.id) == except_machine
            || mw.machine.imported
            || mw.machine.state == MachineState::Archived
        {
            return None;
        }
        let mk = crate::netcond::group_key(&mw.machine)?;
        (mk == group_key).then(|| (mw.node_id.clone(), mw.machine.node_name.clone()))
    })
}

/// Check that a specifically targeted node is eligible for new placement.
fn validate_explicit_node(
    handle: &NodeHandle,
    os: OsFamily,
    net: &NetworkCondition,
    required_node_labels: &[String],
    pin_reason: Option<&str>,
) -> LabResult<()> {
    let name = handle.display_name();
    if !handle.is_online() {
        return Err(LabError::conflict(
            match pin_reason {
                Some(reason) => format!("{reason}, but node '{name}' is offline"),
                None => format!("Compute node '{name}' is offline"),
            },
            Some("Wait for the node to reconnect, or pick another compute node."),
        ));
    }
    if handle.is_quiescing() {
        return Err(LabError::conflict(
            match pin_reason {
                Some(reason) => format!("{reason}, but node '{name}' is restarting for an update"),
                None => format!("Node '{name}' is restarting for an update"),
            },
            Some("Wait for the worker node update to finish and try again."),
        ));
    }
    if handle.version_status() == NodeVersionStatus::Incompatible || handle.is_update_only() {
        return Err(LabError::conflict(
            match pin_reason {
                Some(reason) => format!("{reason}, but node '{name}' has an incompatible version"),
                None => format!("Compute node '{name}' has an incompatible version"),
            },
            Some("Update the worker node to match the controller version first."),
        ));
    }
    if handle.is_draining() {
        return Err(LabError::conflict(
            match pin_reason {
                Some(reason) => format!("{reason}, but node '{name}' is draining"),
                None => format!("Compute node '{name}' is draining and not accepting new machines"),
            },
            Some("Undrain the node or pick another compute node."),
        ));
    }
    if !handle.is_schedulable() {
        return Err(LabError::conflict(
            match pin_reason {
                Some(reason) => format!("{reason}, but node '{name}' is not schedulable"),
                None => format!("Compute node '{name}' is marked unschedulable"),
            },
            Some("Enable scheduling on the node or pick another compute node."),
        ));
    }
    if !handle.supported_os().contains(&os) {
        return Err(LabError::unsupported_with_hint(
            format!("{os:?} machines on compute node '{name}'"),
            "Pick a compute node that supports this operating system, or omit node_id to schedule automatically.",
        ));
    }
    if !required_node_labels.is_empty() {
        let missing = missing_node_labels(&handle.labels(), required_node_labels);
        if !missing.is_empty() {
            return Err(LabError::conflict(
                format!(
                    "Compute node '{name}' is missing required label(s): {}",
                    missing.join(", ")
                ),
                Some(
                    "Pick a node carrying those labels, or add them to this node on Admin -> Nodes.",
                ),
            ));
        }
    }
    crate::netcond::check_available_for_node(handle, net)?;
    Ok(())
}

/// Select placement node(s) for `req.count` machines atomically (caller holds `st.scheduler_lock`).
///
/// Enforces:
/// - Online, `schedulable == true`, `draining == false`, OS compatibility, and `net_*` capabilities.
/// - Optional explicit `req.node_id`.
/// - Node-pinned `isolated` groups (auto-pinning to the node hosting existing members of the group).
/// - Uniform per-node RAM, disk, and `max_vms` admission.
/// - Scoring: `+1000` cached image affinity + highest free-RAM ratio.
/// - Batch spreading across eligible nodes while tracking virtual pending resources.
pub async fn select_nodes(st: &AppState, req: &PlacementRequest<'_>) -> LabResult<Vec<PlacedNode>> {
    let all_machines = db::list_machines_with_nodes(&st.db).await?;

    // 1. Resolve isolated-group pinning (§5.1).
    let requested = req
        .requested_node_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut effective_node_id: Option<String> = requested.map(str::to_owned);
    let mut pin_reason: Option<String> = None;

    if let Some(group_key) = isolated_group_key(req.network_condition, req.owner_id)
        && let Some((group_node_id, group_node_name)) =
            find_isolated_group_node(&all_machines, &group_key, None)
    {
        let group_label = req.network_condition.group.as_deref().unwrap_or("default");
        if let Some(explicit) = requested
            && explicit != group_node_id
        {
            return Err(LabError::conflict(
                format!(
                    "Isolated group '{group_label}' is already active on node '{group_node_name}' ({group_node_id}), not '{explicit}'"
                ),
                Some(&format!(
                    "Omit node_id to auto-pin onto '{group_node_id}', target '{group_node_id}' explicitly, or pick a new isolated group name."
                )),
            ));
        }
        effective_node_id = Some(group_node_id);
        pin_reason = Some(format!(
            "Isolated group '{group_label}' is pinned to node '{group_node_name}'"
        ));
    }

    // 2. Filter candidate nodes.
    let candidates: Vec<Arc<NodeHandle>> = if let Some(ref target_id) = effective_node_id {
        let Some(handle) = st.nodes.get(target_id) else {
            return Err(LabError::not_found(format!("Compute node '{target_id}'")));
        };
        validate_explicit_node(
            &handle,
            req.os,
            req.network_condition,
            &req.required_node_labels,
            pin_reason.as_deref(),
        )?;
        vec![handle]
    } else {
        let os_nodes = st.nodes.nodes_for_os(req.os);
        if os_nodes.is_empty() {
            return Err(LabError::backend(
                format!(
                    "No compute node supporting {:?} is registered on this controller",
                    req.os
                ),
                Some("Enroll a compatible lab-node worker and try again."),
            ));
        }
        let online_os: Vec<_> = os_nodes.iter().filter(|n| n.is_online()).cloned().collect();
        if online_os.is_empty() {
            let names: Vec<_> = os_nodes.iter().map(|n| n.display_name()).collect();
            return Err(LabError::backend(
                format!(
                    "All compatible compute nodes are offline ({})",
                    names.join(", ")
                ),
                Some("Wait for a worker node to reconnect and try again."),
            ));
        }
        let schedulable_os: Vec<_> = online_os
            .iter()
            .filter(|n| {
                n.is_schedulable()
                    && !n.is_draining()
                    && !n.is_quiescing()
                    && !n.is_update_only()
                    && n.version_status() != NodeVersionStatus::Incompatible
            })
            .cloned()
            .collect();
        if schedulable_os.is_empty() {
            return Err(LabError::conflict(
                "All online compatible compute nodes are currently draining, updating, incompatible, or unschedulable",
                Some(
                    "Wait for updates to finish, update incompatible nodes, or undrain a compute node.",
                ),
            ));
        }
        let mut net_ok = Vec::new();
        let mut last_net_err: Option<LabError> = None;
        for handle in schedulable_os {
            match crate::netcond::check_available_for_node(&handle, req.network_condition) {
                Ok(()) => net_ok.push(handle),
                Err(e) => last_net_err = Some(e),
            }
        }
        if net_ok.is_empty() {
            return Err(last_net_err.unwrap_or_else(|| {
                LabError::unsupported_with_hint(
                    format!("{} networks", req.network_condition.label()),
                    "No online schedulable compute node supports this network condition.",
                )
            }));
        }
        if req.required_node_labels.is_empty() {
            net_ok
        } else {
            let labeled: Vec<_> = net_ok
                .into_iter()
                .filter(|h| missing_node_labels(&h.labels(), &req.required_node_labels).is_empty())
                .collect();
            if labeled.is_empty() {
                return Err(LabError::conflict(
                    format!(
                        "No online schedulable compute node has required label(s): {}",
                        req.required_node_labels.join(", ")
                    ),
                    Some(
                        "Add the required label(s) to an eligible node on Admin -> Nodes, or adjust the node label selector.",
                    ),
                ));
            }
            labeled
        }
    };

    // 3. Load budgets for each candidate node.
    let mut budgets = Vec::with_capacity(candidates.len());
    for handle in candidates {
        // Remote nodes that are online must have reported capacity.
        if handle.is_remote() && handle.capacity().is_none() {
            if effective_node_id.is_some() {
                return Err(LabError::backend(
                    format!(
                        "Node '{}' hasn't reported its capacity yet",
                        handle.display_name()
                    ),
                    Some("Wait a few seconds for the node handshake to complete and try again."),
                ));
            }
            continue;
        }
        budgets.push(NodeBudget::load(st, handle, &all_machines, None).await?);
    }
    if budgets.is_empty() {
        return Err(LabError::backend(
            "No online compute node has reported capacity yet",
            Some("Wait a few seconds for node heartbeats to arrive and try again."),
        ));
    }

    // 4. Iteratively place 1..=count machines across eligible nodes (tracking virtual resources).
    let mut placements = Vec::with_capacity(req.count as usize);
    let mut batch_isolated_pin: Option<usize> = None;
    let per_vm_disk_gib = crate::storage::CLONE_NEED_BYTES.div_ceil(1 << 30).max(1);

    for i in 0..req.count {
        let mut best_idx: Option<usize> = None;
        let mut best_score = f64::NEG_INFINITY;
        let mut last_err: Option<LabError> = None;

        for (idx, b) in budgets.iter().enumerate() {
            if let Some(pinned) = batch_isolated_pin
                && idx != pinned
            {
                continue;
            }
            if req.require_wifi && !b.handle.capabilities().wifi_passthrough {
                last_err = Some(LabError::unsupported_with_hint(
                    format!(
                        "USB Wi-Fi passthrough on node '{}'",
                        b.handle.display_name()
                    ),
                    "Pick a Linux KVM compute node with USB Wi-Fi passthrough support.",
                ));
                continue;
            }
            if req.require_wifi && b.free_wifi_adapters.is_empty() {
                last_err = Some(LabError::Capacity {
                    message: format!(
                        "node '{}' has no free USB Wi-Fi adapter available",
                        b.handle.display_name()
                    ),
                    hint: Some(
                        "Detach Wi-Fi from another machine or plug in an additional USB Wi-Fi dongle."
                            .into(),
                    ),
                });
                continue;
            }
            let min_disk = b.min_disk_free_gib(&req.image_cache_keys, req.uncached_image_gib);
            match b.check_fit(req.resources.memory_mib, 1, min_disk) {
                Ok(usable) => {
                    let score = b.score(usable, &req.image_cache_keys);
                    let better = match best_idx {
                        None => true,
                        Some(cur) => {
                            score > best_score
                                || ((score - best_score).abs() < f64::EPSILON
                                    && b.handle.id < budgets[cur].handle.id)
                        }
                    };
                    if better {
                        best_idx = Some(idx);
                        best_score = score;
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }

        let Some(chosen) = best_idx else {
            let reason = last_err.unwrap_or_else(|| LabError::Capacity {
                message: "no compute node has enough free capacity".into(),
                hint: Some("Stop unused machines or pick a smaller size.".into()),
            });
            return Err(if req.count > 1 {
                batch_capacity_error(i, req.count, reason)
            } else {
                reason
            });
        };

        // If creating a batch of machines in a brand-new isolated group, pin the whole batch
        // onto the first chosen node so every VM in the batch shares the same L2 bridge.
        if req.network_condition.mode == NetworkMode::Isolated && batch_isolated_pin.is_none() {
            batch_isolated_pin = Some(chosen);
        }

        let miss_disk = if budgets[chosen].has_cached_image(&req.image_cache_keys) {
            0
        } else {
            req.uncached_image_gib
        };
        let commit_disk = if budgets[chosen].has_reported_capacity {
            per_vm_disk_gib.saturating_add(miss_disk)
        } else {
            0
        };
        budgets[chosen].commit_virtual(req.resources.memory_mib, 1, commit_disk);
        let wifi_adapter = if req.require_wifi {
            Some(budgets[chosen].free_wifi_adapters.remove(0))
        } else {
            None
        };
        placements.push(budgets[chosen].to_placed(wifi_adapter));
    }

    Ok(placements)
}

/// Uniform per-node admission check for an existing target node (start, resume, clone, resize,
/// golden build, or archive restore).
///
/// Does **not** reject draining nodes so existing VMs on a draining node remain controllable (§5.2).
pub async fn admit_node(
    st: &AppState,
    handle: &Arc<NodeHandle>,
    need_mib: u64,
    add_slots: u32,
    min_disk_gib: u64,
    except: Option<Uuid>,
) -> LabResult<()> {
    if !handle.is_online() {
        return Err(LabError::backend(
            format!("Node '{}' is offline", handle.display_name()),
            Some("Wait for the worker node to reconnect and try again."),
        ));
    }
    if handle.is_quiescing() {
        return Err(LabError::conflict(
            "Node is restarting for an update",
            Some("Wait for the worker node update to finish and try again."),
        ));
    }
    if handle.version_status() == NodeVersionStatus::Incompatible || handle.is_update_only() {
        return Err(LabError::conflict(
            format!(
                "Node '{}' has an incompatible version and cannot run workloads",
                handle.display_name()
            ),
            Some("Update the worker node to match the controller version first."),
        ));
    }
    if handle.is_remote() && handle.capacity().is_none() {
        return Err(LabError::backend(
            format!(
                "Node '{}' hasn't reported its capacity yet",
                handle.display_name()
            ),
            Some("Wait a few seconds for the node handshake to complete and try again."),
        ));
    }
    let all_machines = db::list_machines_with_nodes(&st.db).await?;
    let budget = NodeBudget::load(st, handle.clone(), &all_machines, except).await?;
    let effective_min_disk = if min_disk_gib > 0 {
        min_disk_gib
    } else if handle.kind == ProviderKind::Tart {
        TART_MIN_DISK_FREE_GIB
    } else {
        0
    };
    budget.check_fit(need_mib, add_slots, effective_min_disk)?;
    Ok(())
}

/// Pick an online, schedulable, non-draining compute node supporting `kind` (for golden builds
/// and cross-node archive restores, §5.2).
pub fn select_schedulable_node_for_provider(
    st: &AppState,
    kind: ProviderKind,
) -> LabResult<Arc<NodeHandle>> {
    let matching: Vec<_> = st
        .nodes
        .list()
        .into_iter()
        .filter(|n| n.kind == kind)
        .collect();
    if matching.is_empty() {
        let kind_name = db::enc(&kind)?;
        return Err(LabError::backend(
            format!("No {kind_name} compute node is registered on this controller"),
            Some("Enroll a compatible lab-node worker and try again."),
        ));
    }
    let online: Vec<_> = matching.iter().filter(|n| n.is_online()).cloned().collect();
    if online.is_empty() {
        return Err(LabError::backend(
            format!("Node '{}' is offline", matching[0].display_name()),
            Some("Wait for the worker node to reconnect and try again."),
        ));
    }
    online
        .into_iter()
        .find(|n| n.is_schedulable() && !n.is_draining())
        .ok_or_else(|| {
            LabError::conflict(
                "All online compatible compute nodes are currently draining or unschedulable",
                Some("Undrain a compute node before starting a build or restore."),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeProvider;

    #[expect(
        clippy::too_many_arguments,
        reason = "test fixture builder for NodeBudget performance scoring tests"
    )]
    fn budget_with_perf(
        id: &str,
        mem_total_mib: u64,
        mem_avail_mib: u64,
        cached_images: Vec<String>,
        cpu_threads: u32,
        cpu_usage_pct: Option<f32>,
        load_avg_1m: Option<f32>,
        io_pressure_pct: Option<f32>,
    ) -> NodeBudget {
        NodeBudget {
            handle: Arc::new(NodeHandle::local(id, id, Arc::new(FakeProvider::new()), 0)),
            has_reported_capacity: true,
            mem_total_mib,
            mem_avail_mib,
            reserve_mib: 0,
            disk_free_gib: 500,
            cpu_threads,
            cpu_usage_pct,
            load_avg_1m,
            io_pressure_pct,
            running_vms: 0,
            effective_max_vms: None,
            cached_images,
            db_active_on_node: 0,
            db_pending_mib: 0,
            virtual_pending_mib: 0,
            virtual_pending_slots: 0,
            virtual_pending_disk_gib: 0,
            cache_warmed_in_batch: false,
            free_wifi_adapters: Vec::new(),
        }
    }

    #[test]
    fn perf_penalty_is_zero_when_telemetry_absent_or_non_finite() {
        assert!((perf_penalty(None, None, 16, None) - 0.0).abs() < f64::EPSILON);
        assert!(
            (perf_penalty(
                Some(f32::NAN),
                Some(f32::INFINITY),
                16,
                Some(f32::NEG_INFINITY)
            ) - 0.0)
                .abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn scheduler_prefers_less_loaded_node_with_equal_ram_and_cache() {
        let idle = budget_with_perf(
            "node-idle",
            65_536,
            48_000,
            vec!["sha-img".into()],
            16,
            Some(10.0),
            Some(1.0),
            Some(0.5),
        );
        let busy = budget_with_perf(
            "node-busy",
            65_536,
            48_000,
            vec!["sha-img".into()],
            16,
            Some(75.0),
            Some(12.0),
            Some(20.0),
        );
        let keys = vec!["sha-img".to_owned()];
        assert!(idle.score(48_000, &keys) > busy.score(48_000, &keys));
    }

    #[test]
    fn scheduler_keeps_cache_affinity_for_healthy_moderately_loaded_node() {
        let cached_moderate = budget_with_perf(
            "node-cached",
            65_536,
            40_000,
            vec!["sha-img".into()],
            16,
            Some(55.0),
            Some(6.0),
            Some(5.0),
        );
        let uncached_idle = budget_with_perf(
            "node-uncached",
            65_536,
            60_000,
            vec![],
            16,
            Some(5.0),
            Some(0.5),
            Some(0.0),
        );
        let keys = vec!["sha-img".to_owned()];
        assert!(cached_moderate.score(40_000, &keys) > uncached_idle.score(60_000, &keys));
    }

    #[test]
    fn scheduler_avoids_pegged_cpu_load_or_io_saturated_node_even_when_cached() {
        let keys = vec!["sha-img".to_owned()];
        let uncached_idle = budget_with_perf(
            "node-idle",
            65_536,
            48_000,
            vec![],
            16,
            Some(10.0),
            Some(1.0),
            Some(0.0),
        );
        let cpu_pegged = budget_with_perf(
            "node-cpu",
            65_536,
            48_000,
            vec!["sha-img".into()],
            16,
            Some(92.0),
            Some(4.0),
            Some(0.0),
        );
        let load_pegged = budget_with_perf(
            "node-load",
            65_536,
            48_000,
            vec!["sha-img".into()],
            8,
            Some(40.0),
            Some(16.0),
            Some(0.0),
        );
        let io_pegged = budget_with_perf(
            "node-io",
            65_536,
            48_000,
            vec!["sha-img".into()],
            16,
            Some(30.0),
            Some(2.0),
            Some(60.0),
        );
        assert!(uncached_idle.score(48_000, &keys) > cpu_pegged.score(48_000, &keys));
        assert!(uncached_idle.score(48_000, &keys) > load_pegged.score(48_000, &keys));
        assert!(uncached_idle.score(48_000, &keys) > io_pegged.score(48_000, &keys));
    }
}
