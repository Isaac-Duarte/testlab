//! Compute node registry: manages every enrolled Protocol v2 worker node
//! (`lab-node::NodeSession` + `RemoteProvider`) and any in-memory fake/dev node that `labd`
//! can schedule onto.
//!
//! Pure-controller invariant (§1.1): `labd` never links `lab-libvirt` or `lab-tart`. Every real
//! Linux KVM/libvirt or Apple Silicon macOS Tart compute host connects outbound over
//! `/api/node/ws` using Protocol v2 (`lab-node`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use lab_core::{
    ApiError, EvictCacheResponse, LabError, LabResult, NodeCapabilities, NodeCapacity,
    NodeDoctorResponse, NodeInfo, NodeStatus, NodeTransportStats, NodeUpdateOverride,
    NodeUpdateState, NodeVersionStatus, OsFamily, Provider, ProviderKind,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::config::Config;
use crate::db::{self, Db, LOCAL_NODE_ID, NodeRecord};

/// Default supported OS families for a given hypervisor provider kind.
#[must_use]
pub fn default_supported_os(kind: ProviderKind) -> Vec<OsFamily> {
    match kind {
        ProviderKind::Tart => vec![OsFamily::MacOs],
        ProviderKind::Libvirt | ProviderKind::Container => {
            vec![OsFamily::Windows, OsFamily::Linux]
        }
    }
}

/// Compute semver and wire-protocol compatibility status for a worker node relative to `labd` (§7.4).
#[must_use]
pub fn compute_version_status(
    node_version: Option<&str>,
    controller_version: &str,
    protocol_version: Option<u32>,
) -> NodeVersionStatus {
    if let Some(pv) = protocol_version
        && pv != lab_node_proto::PROTOCOL_VERSION
    {
        return NodeVersionStatus::Incompatible;
    }
    let Some(raw_node) = node_version.map(str::trim).filter(|s| !s.is_empty()) else {
        return NodeVersionStatus::UpToDate;
    };
    let Ok(node_v) = semver::Version::parse(raw_node) else {
        return NodeVersionStatus::Incompatible;
    };
    let Ok(ctrl_v) = semver::Version::parse(controller_version.trim()) else {
        return NodeVersionStatus::UpToDate;
    };
    if node_v.major != ctrl_v.major {
        return NodeVersionStatus::Incompatible;
    }
    if ctrl_v.major == 0 && node_v.minor != ctrl_v.minor {
        return NodeVersionStatus::Incompatible;
    }
    if node_v < ctrl_v {
        NodeVersionStatus::UpdateAvailable
    } else {
        NodeVersionStatus::UpToDate
    }
}

/// Default Protocol v2 handshake policy admitting incompatible or deprecated-protocol nodes that
/// advertise `capabilities.remote_update = true` in restricted `update_only` mode so the
/// controller can upgrade them in-band without admitting hypervisor RPCs or streams.
#[must_use]
pub fn default_handshake_policy() -> lab_node::HandshakePolicy {
    Arc::new(|ctx: &lab_node::HandshakeContext<'_>| {
        let status = compute_version_status(
            Some(ctx.node_version),
            env!("CARGO_PKG_VERSION"),
            Some(ctx.negotiated_protocol_version),
        );
        if status == NodeVersionStatus::Incompatible {
            if ctx.capabilities.remote_update {
                return lab_node::HandshakeDecision::UpdateOnly;
            }
            if ctx.negotiated_protocol_version != lab_node_proto::PROTOCOL_VERSION {
                return lab_node::HandshakeDecision::Reject(format!(
                    "Worker protocol version {} is incompatible with controller protocol {} and remote_update is disabled",
                    ctx.negotiated_protocol_version,
                    lab_node_proto::PROTOCOL_VERSION
                ));
            }
            // Semver-incompatible without remote_update: admit update_only so hypervisor RPCs are
            // blocked while admins can still see the node's incompatible status & manual upgrade hint.
            return lab_node::HandshakeDecision::UpdateOnly;
        }
        lab_node::HandshakeDecision::Normal
    })
}

/// Mutable administrative and persisted runtime metadata for a [`NodeHandle`].
#[derive(Debug, Clone)]
struct NodeMeta {
    name: String,
    arch: String,
    target_triple: String,
    draining: bool,
    schedulable: bool,
    memory_reserve_mib: u64,
    max_vms: Option<u32>,
    labels: Vec<String>,
    persisted_capabilities: NodeCapabilities,
    persisted_version: Option<String>,
    persisted_last_seen_at: Option<OffsetDateTime>,
    update_policy: NodeUpdateOverride,
    update_hold_reason: Option<String>,
    update_state: Option<NodeUpdateState>,
    target_version: Option<String>,
    active_update_job_id: Option<Uuid>,
    last_update_at: Option<OffsetDateTime>,
    last_update_error: Option<ApiError>,
}

/// Transport backing a registered compute node.
pub enum NodeTransport {
    /// In-memory local provider used strictly for `dev_fake_provider`, `e2e`, and unit tests.
    Local {
        provider: Arc<dyn Provider>,
        capabilities: RwLock<NodeCapabilities>,
        capacity: RwLock<Option<Box<NodeCapacity>>>,
        online: AtomicBool,
    },
    /// Protocol v2 outbound WebSocket worker (`lab-node::NodeSession` + `RemoteProvider`).
    RemoteV2 {
        session: Arc<lab_node::NodeSession>,
        provider: Arc<dyn Provider>,
    },
}

/// Runtime handle for one compute node registered with `labd`.
pub struct NodeHandle {
    pub id: String,
    pub kind: ProviderKind,
    pub supported_os: Vec<OsFamily>,
    meta: RwLock<NodeMeta>,
    quiescing: AtomicBool,
    pub transport: NodeTransport,
}

impl NodeHandle {
    /// Construct an in-memory local node handle (for `dev_fake_provider`, `e2e`, and tests).
    pub fn local(
        id: impl Into<String>,
        name: impl Into<String>,
        provider: Arc<dyn Provider>,
        memory_reserve_mib: u64,
    ) -> Self {
        let kind = provider.kind();
        let default_caps = NodeCapabilities {
            live_snapshots: true,
            hibernate: true,
            send_key: true,
            send_mouse: true,
            net_offline: true,
            net_isolated: true,
            net_slow_tc: true,
            flatten_disk: true,
            archive_export: true,
            domain_stats: true,
            cdrom_media: kind == ProviderKind::Libvirt,
            remote_update: false,
            thermal_sensors: kind == ProviderKind::Libvirt,
            battery_emulation: kind == ProviderKind::Libvirt,
            wifi_passthrough: kind == ProviderKind::Libvirt,
        };
        Self {
            id: id.into(),
            kind,
            supported_os: default_supported_os(kind),
            meta: RwLock::new(NodeMeta {
                name: name.into(),
                arch: std::env::consts::ARCH.to_owned(),
                target_triple: String::new(),
                draining: false,
                schedulable: true,
                memory_reserve_mib,
                max_vms: None,
                labels: Vec::new(),
                persisted_capabilities: default_caps.clone(),
                persisted_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                persisted_last_seen_at: Some(OffsetDateTime::now_utc()),
                update_policy: NodeUpdateOverride::Inherit,
                update_hold_reason: None,
                update_state: None,
                target_version: None,
                active_update_job_id: None,
                last_update_at: None,
                last_update_error: None,
            }),
            quiescing: AtomicBool::new(false),
            transport: NodeTransport::Local {
                provider,
                capabilities: RwLock::new(default_caps),
                capacity: RwLock::new(None),
                online: AtomicBool::new(true),
            },
        }
    }

    /// Construct a Protocol v2 remote node handle backed by [`lab_node::NodeSession`].
    pub fn remote_v2(
        record: &NodeRecord,
        session: Arc<lab_node::NodeSession>,
        stop_timeout_secs: u64,
    ) -> Self {
        let provider: Arc<dyn Provider> = Arc::new(lab_node::RemoteProvider::new(
            session.clone(),
            record.provider,
            stop_timeout_secs,
        ));
        Self {
            id: record.id.clone(),
            kind: record.provider,
            supported_os: default_supported_os(record.provider),
            meta: RwLock::new(NodeMeta {
                name: record.name.clone(),
                arch: record.arch.clone(),
                target_triple: record.target_triple.clone(),
                draining: record.draining,
                schedulable: record.schedulable,
                memory_reserve_mib: record.memory_reserve_mib,
                max_vms: record.max_vms,
                labels: record.labels.clone(),
                persisted_capabilities: record.capabilities.clone(),
                persisted_version: record.version.clone(),
                persisted_last_seen_at: record.last_seen_at,
                update_policy: record.update_policy,
                update_hold_reason: record.update_hold_reason.clone(),
                update_state: None,
                target_version: None,
                active_update_job_id: None,
                last_update_at: record.last_update_at,
                last_update_error: record.last_update_error.clone(),
            }),
            quiescing: AtomicBool::new(false),
            transport: NodeTransport::RemoteV2 { session, provider },
        }
    }

    /// Synchronize live in-memory metadata from an updated PostgreSQL [`NodeRecord`].
    pub fn apply_record(&self, rec: &NodeRecord) {
        {
            let mut meta = crate::write_unpoison(&self.meta);
            meta.name.clone_from(&rec.name);
            if !rec.arch.is_empty() {
                meta.arch.clone_from(&rec.arch);
            }
            if !rec.target_triple.is_empty() {
                meta.target_triple.clone_from(&rec.target_triple);
            }
            meta.draining = rec.draining;
            meta.schedulable = rec.schedulable;
            meta.memory_reserve_mib = rec.memory_reserve_mib;
            meta.max_vms = rec.max_vms;
            meta.labels.clone_from(&rec.labels);
            meta.persisted_capabilities = rec.capabilities.clone();
            if rec.version.is_some() {
                meta.persisted_version.clone_from(&rec.version);
            }
            if rec.last_seen_at.is_some() {
                meta.persisted_last_seen_at = rec.last_seen_at;
            }
            meta.update_policy = rec.update_policy;
            meta.update_hold_reason.clone_from(&rec.update_hold_reason);
            meta.last_update_at = rec.last_update_at;
            meta.last_update_error.clone_from(&rec.last_update_error);
        }
        if let NodeTransport::RemoteV2 { session, .. } = &self.transport {
            session.update_policy(rec.memory_reserve_mib, rec.max_vms);
        }
    }

    /// Human-readable display name.
    #[must_use]
    pub fn display_name(&self) -> String {
        let configured = crate::read_unpoison(&self.meta).name.clone();
        if !configured.trim().is_empty() {
            return configured;
        }
        match &self.transport {
            NodeTransport::Local { .. } => self.id.clone(),
            NodeTransport::RemoteV2 { session, .. } => session.snapshot().node_name,
        }
    }

    /// CPU architecture string.
    #[must_use]
    pub fn arch(&self) -> String {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session
                .snapshot()
                .arch
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| crate::read_unpoison(&self.meta).arch.clone()),
            NodeTransport::Local { .. } => crate::read_unpoison(&self.meta).arch.clone(),
        }
    }

    /// Whether this node is currently draining (blocks new creates, builds, restores).
    #[must_use]
    pub fn is_draining(&self) -> bool {
        crate::read_unpoison(&self.meta).draining
    }

    /// Whether this node is marked schedulable.
    #[must_use]
    pub fn is_schedulable(&self) -> bool {
        crate::read_unpoison(&self.meta).schedulable
    }

    /// Whether this node is online, schedulable, not draining, not quiescing, and version-compatible.
    #[must_use]
    pub fn is_schedulable_online(&self) -> bool {
        self.is_online()
            && self.is_schedulable()
            && !self.is_draining()
            && !self.is_quiescing()
            && !self.is_update_only()
            && self.version_status() != NodeVersionStatus::Incompatible
    }

    /// Enable or disable the transient in-memory quiesce gate used right before restarting this
    /// node for an update.
    pub fn set_quiescing(&self, quiescing: bool) {
        self.quiescing.store(quiescing, Ordering::Release);
        if let NodeTransport::RemoteV2 { session, .. } = &self.transport {
            session.set_quiescing(quiescing);
        }
    }

    /// Returns `true` while the transient update quiesce gate is active on this node.
    #[must_use]
    pub fn is_quiescing(&self) -> bool {
        if self.quiescing.load(Ordering::Acquire) {
            return true;
        }
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.is_quiescing(),
            NodeTransport::Local { .. } => false,
        }
    }

    /// Returns `true` when this worker is connected in restricted `update_only` version-skew mode.
    #[must_use]
    pub fn is_update_only(&self) -> bool {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.is_update_only(),
            NodeTransport::Local { .. } => false,
        }
    }

    /// Current semver & wire-protocol compatibility status relative to `labd`.
    #[must_use]
    pub fn version_status(&self) -> NodeVersionStatus {
        let meta = crate::read_unpoison(&self.meta);
        let (version, protocol_version) = match &self.transport {
            NodeTransport::Local { .. } => (meta.persisted_version.clone(), None),
            NodeTransport::RemoteV2 { session, .. } => {
                let snap = session.snapshot();
                (
                    snap.version.or_else(|| meta.persisted_version.clone()),
                    snap.protocol_version,
                )
            }
        };
        compute_version_status(
            version.as_deref(),
            env!("CARGO_PKG_VERSION"),
            protocol_version,
        )
    }

    /// Latest worker version string (live session preferred over persisted DB value).
    #[must_use]
    pub fn version(&self) -> Option<String> {
        let persisted = crate::read_unpoison(&self.meta).persisted_version.clone();
        match &self.transport {
            NodeTransport::Local { .. } => persisted,
            NodeTransport::RemoteV2 { session, .. } => session.snapshot().version.or(persisted),
        }
    }

    /// Ephemeral process boot identifier reported by the active worker session, if any.
    #[must_use]
    pub fn boot_id(&self) -> Option<String> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.snapshot().boot_id,
            NodeTransport::Local { .. } => None,
        }
    }

    /// Configured per-node update policy override.
    #[must_use]
    pub fn update_policy(&self) -> NodeUpdateOverride {
        crate::read_unpoison(&self.meta).update_policy
    }

    /// Optional hold reason when pinned.
    #[must_use]
    pub fn update_hold_reason(&self) -> Option<String> {
        crate::read_unpoison(&self.meta).update_hold_reason.clone()
    }

    /// Update the live active update state projected onto [`NodeInfo`].
    pub fn set_active_update(
        &self,
        state: Option<NodeUpdateState>,
        target_version: Option<String>,
        job_id: Option<Uuid>,
    ) {
        let mut meta = crate::write_unpoison(&self.meta);
        meta.update_state = state;
        meta.target_version = target_version;
        meta.active_update_job_id = job_id;
    }

    /// Update the persisted last-update outcome projected onto [`NodeInfo`].
    pub fn set_last_update(&self, at: Option<OffsetDateTime>, error: Option<ApiError>) {
        let mut meta = crate::write_unpoison(&self.meta);
        if at.is_some() {
            meta.last_update_at = at;
        }
        meta.last_update_error = error;
    }

    /// Current active in-flight RPC count on a remote session (`0` for local nodes).
    #[must_use]
    pub fn active_rpc_count(&self) -> usize {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.active_rpc_count(),
            NodeTransport::Local { .. } => 0,
        }
    }

    /// Current active multiplexed stream count on a remote session (`0` for local nodes).
    #[must_use]
    pub fn active_stream_count(&self) -> usize {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.active_stream_count(),
            NodeTransport::Local { .. } => 0,
        }
    }

    /// Configured server-side minimum RAM reserve in MiB.
    #[must_use]
    pub fn memory_reserve_mib(&self) -> u64 {
        crate::read_unpoison(&self.meta).memory_reserve_mib
    }

    /// Configured optional maximum concurrent VM slots.
    #[must_use]
    pub fn max_vms(&self) -> Option<u32> {
        let configured = crate::read_unpoison(&self.meta).max_vms;
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => {
                let live = session.snapshot().effective_max_vms;
                match (configured, live) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            }
            NodeTransport::Local { .. } => configured,
        }
    }

    /// Configured placement labels.
    #[must_use]
    pub fn labels(&self) -> Vec<String> {
        crate::read_unpoison(&self.meta).labels.clone()
    }

    /// Whether this node is a remote Protocol v2 worker (vs an in-memory local fake/dev node).
    #[must_use]
    pub fn is_remote(&self) -> bool {
        matches!(self.transport, NodeTransport::RemoteV2 { .. })
    }

    /// Whether the node is currently reachable.
    #[must_use]
    pub fn is_online(&self) -> bool {
        match &self.transport {
            NodeTransport::Local { online, .. } => online.load(Ordering::Acquire),
            NodeTransport::RemoteV2 { session, .. } => session.is_online(),
        }
    }

    /// Toggle online state on a local fake node handle (for offline-node unit/integration tests).
    pub fn set_local_online(&self, online: bool) {
        if let NodeTransport::Local {
            online: ref flag, ..
        } = self.transport
        {
            flag.store(online, Ordering::Release);
        }
    }

    /// Override capabilities on a local fake node handle (for `e2e` and unit tests).
    pub fn set_local_capabilities(&self, caps: NodeCapabilities) {
        if let NodeTransport::Local {
            capabilities: ref lock,
            ..
        } = self.transport
        {
            *crate::write_unpoison(lock) = caps.clone();
            crate::write_unpoison(&self.meta).persisted_capabilities = caps;
        }
    }

    /// Override reported hardware capacity on a local fake node handle (for multi-node scheduler tests).
    pub fn set_local_capacity(&self, cap: Option<NodeCapacity>) {
        if let NodeTransport::Local {
            capacity: ref lock, ..
        } = self.transport
        {
            *crate::write_unpoison(lock) = cap.map(Box::new);
        }
    }

    /// Override `draining` flag in memory (tests; production mutates via DB + [`Self::apply_record`]).
    pub fn set_draining(&self, draining: bool) {
        crate::write_unpoison(&self.meta).draining = draining;
    }

    /// Override `schedulable` flag in memory (tests; production mutates via DB + [`Self::apply_record`]).
    pub fn set_schedulable(&self, schedulable: bool) {
        crate::write_unpoison(&self.meta).schedulable = schedulable;
    }

    /// Override `max_vms` in memory (tests).
    pub fn set_max_vms(&self, max_vms: Option<u32>) {
        crate::write_unpoison(&self.meta).max_vms = max_vms;
    }

    /// Underlying [`Provider`] trait object.
    #[must_use]
    pub fn provider(&self) -> Arc<dyn Provider> {
        match &self.transport {
            NodeTransport::Local { provider, .. } | NodeTransport::RemoteV2 { provider, .. } => {
                provider.clone()
            }
        }
    }

    /// Return the underlying [`Provider`] if online, or fail fast with an offline backend error.
    pub fn require_online_provider(&self) -> LabResult<Arc<dyn Provider>> {
        if !self.is_online() {
            return Err(LabError::backend(
                format!("Node '{}' is offline", self.display_name()),
                Some("Wait for the worker node to reconnect and try again."),
            ));
        }
        Ok(self.provider())
    }

    /// Supported OS families reported by the live session or derived from provider kind.
    #[must_use]
    pub fn supported_os(&self) -> Vec<OsFamily> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => {
                let snap = session.snapshot();
                if snap.supported_os.is_empty() {
                    self.supported_os.clone()
                } else {
                    snap.supported_os
                }
            }
            NodeTransport::Local { .. } => self.supported_os.clone(),
        }
    }

    /// Latest live capacity snapshot reported by this node, if available.
    #[must_use]
    pub fn capacity(&self) -> Option<NodeCapacity> {
        let reserve = self.memory_reserve_mib();
        match &self.transport {
            NodeTransport::Local { capacity, .. } => {
                let mut cap = crate::read_unpoison(capacity).as_deref().cloned()?;
                cap.memory_reserved_mib = reserve;
                Some(cap)
            }
            NodeTransport::RemoteV2 { session, .. } => {
                let mut cap = session.capacity()?;
                cap.memory_reserved_mib = reserve;
                if let Some(limit) = self.max_vms() {
                    cap.max_vms = if self.kind == ProviderKind::Tart {
                        limit.min(lab_core::MAX_MACOS_CONCURRENT_VMS)
                    } else {
                        limit
                    };
                }
                Some(cap)
            }
        }
    }

    /// Latest runtime capabilities reported by this node.
    #[must_use]
    pub fn capabilities(&self) -> NodeCapabilities {
        match &self.transport {
            NodeTransport::Local { capabilities, .. } => crate::read_unpoison(capabilities).clone(),
            NodeTransport::RemoteV2 { session, .. } => {
                if session.is_online() {
                    session.capabilities()
                } else {
                    let live = session.capabilities();
                    if live == NodeCapabilities::default() {
                        crate::read_unpoison(&self.meta)
                            .persisted_capabilities
                            .clone()
                    } else {
                        live
                    }
                }
            }
        }
    }

    /// Public [`NodeInfo`] projection for `GET /api/nodes`, `GET /api/nodes/{id}`, and
    /// [`lab_core::HostCapacity::nodes`].
    #[must_use]
    pub fn node_info(&self) -> NodeInfo {
        let meta = crate::read_unpoison(&self.meta).clone();
        let (
            status,
            version,
            protocol_version,
            target_triple,
            last_seen_at,
            capacity,
            capabilities,
            arch,
            supported_os,
            max_vms,
            transport,
        ) = match &self.transport {
            NodeTransport::Local { .. } => (
                if self.is_online() {
                    NodeStatus::Online
                } else {
                    NodeStatus::Offline
                },
                meta.persisted_version.clone(),
                None,
                (!meta.target_triple.trim().is_empty()).then(|| meta.target_triple.clone()),
                meta.persisted_last_seen_at
                    .or_else(|| Some(OffsetDateTime::now_utc())),
                self.capacity(),
                self.capabilities(),
                meta.arch.clone(),
                self.supported_os.clone(),
                meta.max_vms,
                None,
            ),
            NodeTransport::RemoteV2 { session, .. } => {
                let snap = session.snapshot();
                let version = snap.version.or_else(|| meta.persisted_version.clone());
                let target_triple =
                    snap.target_triple
                        .filter(|t| !t.trim().is_empty())
                        .or_else(|| {
                            (!meta.target_triple.trim().is_empty())
                                .then(|| meta.target_triple.clone())
                        });
                let last_seen_at = snap.last_seen_at.or(meta.persisted_last_seen_at);
                let arch = snap
                    .arch
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| meta.arch.clone());
                let supported_os = if snap.supported_os.is_empty() {
                    self.supported_os.clone()
                } else {
                    snap.supported_os
                };
                let max_vms = self.max_vms();
                let capabilities = self.capabilities();
                let capacity = self.capacity();
                (
                    snap.status,
                    version,
                    snap.protocol_version,
                    target_triple,
                    last_seen_at,
                    capacity,
                    capabilities,
                    arch,
                    supported_os,
                    max_vms,
                    Some(snap.transport),
                )
            }
        };
        let version_status = compute_version_status(
            version.as_deref(),
            env!("CARGO_PKG_VERSION"),
            protocol_version,
        );
        NodeInfo {
            id: self.id.clone(),
            name: self.display_name(),
            provider: self.kind,
            arch,
            supported_os,
            status,
            draining: meta.draining,
            schedulable: meta.schedulable,
            memory_reserve_mib: meta.memory_reserve_mib,
            max_vms,
            labels: meta.labels,
            capabilities,
            version,
            version_status,
            last_seen_at,
            capacity,
            transport,
            update_policy: meta.update_policy,
            target_triple,
            update_hold_reason: meta.update_hold_reason,
            update_state: meta.update_state,
            target_version: meta.target_version,
            active_update_job_id: meta.active_update_job_id,
            last_update_at: meta.last_update_at,
            last_update_error: meta.last_update_error,
        }
    }

    /// Live WebSocket transport metrics for remote Protocol v2 nodes (`None` for local nodes).
    #[must_use]
    pub fn transport_stats(&self) -> Option<NodeTransportStats> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => Some(session.transport_stats()),
            NodeTransport::Local { .. } => None,
        }
    }

    /// Run host diagnostic checks (`NodeRpcOp::Doctor`) on this compute node.
    pub async fn doctor(&self) -> LabResult<NodeDoctorResponse> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => {
                if !session.is_online() {
                    return Err(LabError::conflict(
                        format!("Compute node '{}' is offline", self.display_name()),
                        Some("Wait for the worker node to reconnect and try again."),
                    ));
                }
                session.doctor().await
            }
            NodeTransport::Local { .. } => Err(LabError::unsupported_with_hint(
                "Remote node diagnostics",
                "Diagnostics are only supported on enrolled remote lab-node workers.",
            )),
        }
    }

    /// Evict specific SHA-256 digests and/or all unused cached artifacts (`NodeRpcOp::EvictCache`)
    /// from this compute node's local artifact cache.
    pub async fn evict_cache(
        &self,
        sha256s: Vec<String>,
        all_unused: bool,
    ) -> LabResult<EvictCacheResponse> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => {
                if !session.is_online() {
                    return Err(LabError::conflict(
                        format!("Compute node '{}' is offline", self.display_name()),
                        Some("Wait for the worker node to reconnect and try again."),
                    ));
                }
                session.evict_cache(sha256s, all_unused).await
            }
            NodeTransport::Local { .. } => Err(LabError::unsupported_with_hint(
                "Remote node cache eviction",
                "Cache eviction is only supported on enrolled remote lab-node workers.",
            )),
        }
    }

    /// Underlying Protocol v2 [`lab_node::NodeSession`], if this handle wraps one.
    #[must_use]
    pub fn v2_session(&self) -> Option<Arc<lab_node::NodeSession>> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => Some(session.clone()),
            NodeTransport::Local { .. } => None,
        }
    }

    /// Forcefully close any active remote WebSocket session.
    pub fn disconnect(&self, reason: &str) {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.disconnect(reason),
            NodeTransport::Local { online, .. } => online.store(false, Ordering::Release),
        }
    }
}

/// Concurrent registry of all compute nodes (`RwLock<HashMap<NodeId, Arc<NodeHandle>>>`)
/// backed by the PostgreSQL `nodes` table (§2.2).
#[derive(Default)]
pub struct NodeRegistry {
    nodes: RwLock<HashMap<String, Arc<NodeHandle>>>,
    event_listener: RwLock<Option<lab_node::NodeSessionEventListener>>,
}

impl NodeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a non-blocking session lifecycle & heartbeat observer onto all currently
    /// registered and future remote [`lab_node::NodeSession`]s (never holds locks while
    /// invoking the listener).
    pub fn set_event_listener(&self, listener: lab_node::NodeSessionEventListener) {
        let handles = self.list();
        for handle in handles {
            if let Some(session) = handle.v2_session() {
                session.set_event_listener(listener.clone());
            }
        }
        *crate::write_unpoison(&self.event_listener) = Some(listener);
    }

    /// Register or replace a node handle by its `id`.
    pub fn register(&self, handle: Arc<NodeHandle>) {
        let listener = crate::read_unpoison(&self.event_listener).clone();
        if let (Some(session), Some(cb)) = (handle.v2_session(), listener) {
            session.set_event_listener(cb);
        }
        crate::write_unpoison(&self.nodes).insert(handle.id.clone(), handle);
    }

    /// Remove a node handle by id, returning it if present.
    pub fn remove(&self, node_id: &str) -> Option<Arc<NodeHandle>> {
        crate::write_unpoison(&self.nodes).remove(node_id)
    }

    /// Look up a node handle by its `node_id`.
    #[must_use]
    pub fn get(&self, node_id: &str) -> Option<Arc<NodeHandle>> {
        crate::read_unpoison(&self.nodes).get(node_id).cloned()
    }

    /// All registered node handles, sorted deterministically by `id`.
    #[must_use]
    pub fn list(&self) -> Vec<Arc<NodeHandle>> {
        let mut out: Vec<_> = crate::read_unpoison(&self.nodes)
            .values()
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// All currently online node handles, sorted deterministically by `id`.
    #[must_use]
    pub fn online_nodes(&self) -> Vec<Arc<NodeHandle>> {
        self.list().into_iter().filter(|n| n.is_online()).collect()
    }

    /// Public [`NodeInfo`] snapshots of all registered compute nodes.
    #[must_use]
    pub fn all_node_infos(&self) -> Vec<NodeInfo> {
        self.list().into_iter().map(|n| n.node_info()).collect()
    }

    /// Public [`NodeInfo`] snapshots of remote Protocol v2 worker nodes.
    #[must_use]
    pub fn remote_node_infos(&self) -> Vec<NodeInfo> {
        self.list()
            .into_iter()
            .filter(|n| n.is_remote())
            .map(|n| n.node_info())
            .collect()
    }

    /// Whether any remote worker node is registered.
    #[must_use]
    pub fn has_remote_nodes(&self) -> bool {
        crate::read_unpoison(&self.nodes)
            .values()
            .any(|n| n.is_remote())
    }

    /// Whether any node with `kind` is registered.
    #[must_use]
    pub fn has_provider(&self, kind: ProviderKind) -> bool {
        crate::read_unpoison(&self.nodes)
            .values()
            .any(|n| n.kind == kind)
    }

    /// Find an online schedulable node matching `kind`, falling back to any online or registered node matching `kind`.
    #[must_use]
    pub fn first_for_provider(&self, kind: ProviderKind) -> Option<Arc<NodeHandle>> {
        let all = self.list();
        all.iter()
            .find(|n| n.kind == kind && n.is_schedulable_online())
            .or_else(|| all.iter().find(|n| n.kind == kind && n.is_online()))
            .or_else(|| all.iter().find(|n| n.kind == kind))
            .cloned()
    }

    /// All registered nodes supporting `os`.
    #[must_use]
    pub fn nodes_for_os(&self, os: OsFamily) -> Vec<Arc<NodeHandle>> {
        self.list()
            .into_iter()
            .filter(|n| n.supported_os().contains(&os))
            .collect()
    }

    /// First online schedulable node supporting `os`.
    #[must_use]
    pub fn first_online_for_os(&self, os: OsFamily) -> Option<Arc<NodeHandle>> {
        self.list()
            .into_iter()
            .find(|n| n.is_schedulable_online() && n.supported_os().contains(&os))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        crate::read_unpoison(&self.nodes).is_empty()
    }
}

/// Build a [`NodeRegistry`] from PostgreSQL `nodes` rows (pure-controller mode, §1.1).
///
/// When `config.dev_fake_provider` is enabled (dev/demo only), also seeds an in-memory
/// [`crate::fake::FakeProvider`] local node. All real Linux KVM and macOS Tart compute nodes
/// are hydrated exclusively from PostgreSQL `nodes` as Protocol v2 [`lab_node::NodeSession`]s.
pub async fn build_nodes(
    config: &Config,
    db: &Db,
    instance_id: &str,
) -> anyhow::Result<Arc<NodeRegistry>> {
    let registry = Arc::new(NodeRegistry::new());

    if config.dev_fake_provider {
        tracing::warn!(
            "!!! dev_fake_provider is ON: machines are simulated in memory, nothing real is created !!!"
        );
        let rec =
            db::ensure_local_node(db, ProviderKind::Libvirt, config.memory_reserve_mib).await?;
        let handle = Arc::new(NodeHandle::local(
            LOCAL_NODE_ID,
            &rec.name,
            Arc::new(crate::fake::FakeProvider::new()),
            rec.memory_reserve_mib,
        ));
        handle.apply_record(&rec);
        registry.register(handle);
    }

    // Hydrate all DB-enrolled worker nodes as Protocol v2 NodeSessions.
    for rec in db::list_nodes(db).await? {
        if rec.id == LOCAL_NODE_ID || registry.get(&rec.id).is_some() {
            continue;
        }
        let mut session_cfg = lab_node::NodeSessionConfig::new(&rec.id, &rec.name, instance_id)
            .with_expected_provider(rec.provider)
            .with_max_vms(rec.max_vms)
            .with_memory_reserve_mib(rec.memory_reserve_mib)
            .with_artifact_storage_origin(config.artifacts.storage_origin())
            .with_handshake_policy(default_handshake_policy());
        session_cfg.artifact_chunk_bytes = config.artifacts.part_size_bytes();
        let session = Arc::new(lab_node::NodeSession::new(session_cfg));
        registry.register(Arc::new(NodeHandle::remote_v2(
            &rec,
            session,
            config.stop_timeout_secs,
        )));
    }

    if registry.is_empty() {
        tracing::info!(
            "no compute nodes enrolled yet: mint a join token via POST /api/nodes/join-tokens and enroll a lab-node worker"
        );
    }
    Ok(registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_status_detects_up_to_date_update_and_incompatible() {
        assert_eq!(
            compute_version_status(
                Some("0.1.0"),
                "0.1.0",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::UpToDate
        );
        assert_eq!(
            compute_version_status(
                Some("0.1.0"),
                "0.1.2",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::UpdateAvailable
        );
        assert_eq!(
            compute_version_status(
                Some("0.1.3"),
                "0.1.2",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::UpToDate
        );
        assert_eq!(
            compute_version_status(
                Some("0.1.0"),
                "0.2.0",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::Incompatible
        );
        assert_eq!(
            compute_version_status(
                Some("1.0.0"),
                "1.2.0",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::UpdateAvailable
        );
        assert_eq!(
            compute_version_status(
                Some("1.0.0"),
                "2.0.0",
                Some(lab_node_proto::PROTOCOL_VERSION)
            ),
            NodeVersionStatus::Incompatible
        );
        assert_eq!(
            compute_version_status(Some("not-semver"), "0.1.0", None),
            NodeVersionStatus::Incompatible
        );
        assert_eq!(
            compute_version_status(Some("0.1.0"), "0.1.0", Some(1)),
            NodeVersionStatus::Incompatible
        );
        assert_eq!(
            compute_version_status(None, "0.1.0", None),
            NodeVersionStatus::UpToDate
        );
    }
}
