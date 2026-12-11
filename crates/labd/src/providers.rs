//! Compute node registry: manages every local (Phase 1 bridge) and remote worker node
//! (`lab-node` Protocol v2 and legacy `lab-tart` v1) that `labd` can drive.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use lab_core::{
    LabError, LabResult, NodeCapabilities, NodeCapacity, NodeInfo, NodeStatus, OsFamily, Provider,
    ProviderKind,
};
use time::OffsetDateTime;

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

/// Transport backing a registered compute node.
pub enum NodeTransport {
    /// Phase 1 in-process local provider (`LibvirtProvider` or `FakeProvider`).
    Local {
        provider: Arc<dyn Provider>,
        capabilities: NodeCapabilities,
        online: AtomicBool,
    },
    /// Protocol v2 outbound WebSocket worker (`lab-node::NodeSession` + `RemoteProvider`).
    RemoteV2 {
        session: Arc<lab_node::NodeSession>,
        provider: Arc<dyn Provider>,
    },
    /// Legacy Tart v1 outbound WebSocket worker (`lab-tart::NodeHub` + `TartProvider`).
    RemoteTartV1 {
        hub: Arc<lab_tart::NodeHub>,
        provider: Arc<dyn Provider>,
    },
}

/// Runtime handle for one compute node registered with `labd`.
pub struct NodeHandle {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub supported_os: Vec<OsFamily>,
    pub memory_reserve_mib: u64,
    pub max_vms: Option<u32>,
    /// Lowercase hex SHA-256 of the node's `labnode_...` secret (for pre-upgrade auth).
    pub token_sha256: Option<String>,
    pub transport: NodeTransport,
}

impl NodeHandle {
    /// Construct a Phase 1 in-process local node handle (`id = "local"`).
    pub fn local(
        id: impl Into<String>,
        name: impl Into<String>,
        provider: Arc<dyn Provider>,
        memory_reserve_mib: u64,
    ) -> Self {
        let kind = provider.kind();
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            supported_os: default_supported_os(kind),
            memory_reserve_mib,
            max_vms: None,
            token_sha256: None,
            transport: NodeTransport::Local {
                provider,
                capabilities: NodeCapabilities {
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
                },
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
            name: record.name.clone(),
            kind: record.provider,
            supported_os: default_supported_os(record.provider),
            memory_reserve_mib: record.memory_reserve_mib,
            max_vms: record.max_vms,
            token_sha256: Some(record.token_hash.clone()),
            transport: NodeTransport::RemoteV2 { session, provider },
        }
    }

    /// Construct a legacy Tart v1 remote node handle backed by [`lab_tart::NodeHub`].
    pub fn remote_tart_v1(
        id: impl Into<String>,
        name: impl Into<String>,
        hub: Arc<lab_tart::NodeHub>,
        stop_timeout_secs: u64,
        memory_reserve_mib: u64,
        max_vms: u32,
        token_sha256: Option<String>,
    ) -> Self {
        let provider: Arc<dyn Provider> =
            Arc::new(lab_tart::TartProvider::new(hub.clone(), stop_timeout_secs));
        Self {
            id: id.into(),
            name: name.into(),
            kind: ProviderKind::Tart,
            supported_os: vec![OsFamily::MacOs],
            memory_reserve_mib,
            max_vms: Some(max_vms),
            token_sha256,
            transport: NodeTransport::RemoteTartV1 { hub, provider },
        }
    }

    /// Human-readable name (live handshake name when connected, otherwise configured name).
    #[must_use]
    pub fn display_name(&self) -> String {
        match &self.transport {
            NodeTransport::Local { .. } => self.name.clone(),
            NodeTransport::RemoteV2 { session, .. } => session.snapshot().node_name,
            NodeTransport::RemoteTartV1 { hub, .. } => hub.node_info().name,
        }
    }

    /// Whether this node is a remote worker (vs the Phase 1 in-process local bridge).
    #[must_use]
    pub fn is_remote(&self) -> bool {
        !matches!(self.transport, NodeTransport::Local { .. })
    }

    /// Whether the node is currently reachable.
    #[must_use]
    pub fn is_online(&self) -> bool {
        match &self.transport {
            NodeTransport::Local { online, .. } => online.load(Ordering::Acquire),
            NodeTransport::RemoteV2 { session, .. } => session.is_online(),
            NodeTransport::RemoteTartV1 { hub, .. } => hub.is_online(),
        }
    }

    /// Toggle online state on a local node handle (for offline-node unit/integration tests).
    pub fn set_local_online(&self, online: bool) {
        if let NodeTransport::Local {
            online: ref flag, ..
        } = self.transport
        {
            flag.store(online, Ordering::Release);
        }
    }

    /// Underlying [`Provider`] trait object.
    #[must_use]
    pub fn provider(&self) -> Arc<dyn Provider> {
        match &self.transport {
            NodeTransport::Local { provider, .. }
            | NodeTransport::RemoteV2 { provider, .. }
            | NodeTransport::RemoteTartV1 { provider, .. } => provider.clone(),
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
            _ => self.supported_os.clone(),
        }
    }

    /// Latest live capacity snapshot reported by this node (if remote and connected).
    #[must_use]
    pub fn capacity(&self) -> Option<NodeCapacity> {
        match &self.transport {
            NodeTransport::Local { .. } => None,
            NodeTransport::RemoteV2 { session, .. } => {
                let mut cap = session.capacity()?;
                cap.memory_reserved_mib = cap.memory_reserved_mib.max(self.memory_reserve_mib);
                Some(cap)
            }
            NodeTransport::RemoteTartV1 { hub, .. } => {
                let mut cap = hub.capacity()?;
                cap.memory_reserved_mib = cap.memory_reserved_mib.max(self.memory_reserve_mib);
                Some(cap)
            }
        }
    }

    /// Latest runtime capabilities reported by this node.
    #[must_use]
    pub fn capabilities(&self) -> NodeCapabilities {
        match &self.transport {
            NodeTransport::Local { capabilities, .. } => capabilities.clone(),
            NodeTransport::RemoteV2 { session, .. } => session.capabilities(),
            NodeTransport::RemoteTartV1 { .. } => NodeCapabilities {
                net_offline: true,
                hibernate: true,
                ..NodeCapabilities::default()
            },
        }
    }

    /// Public [`NodeInfo`] projection for `GET /api/nodes` and [`lab_core::HostCapacity::nodes`].
    #[must_use]
    pub fn node_info(&self) -> NodeInfo {
        match &self.transport {
            NodeTransport::Local { .. } => NodeInfo {
                id: self.id.clone(),
                name: self.name.clone(),
                provider: self.kind,
                status: if self.is_online() {
                    NodeStatus::Online
                } else {
                    NodeStatus::Offline
                },
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                last_seen_at: Some(OffsetDateTime::now_utc()),
                capacity: None,
            },
            NodeTransport::RemoteV2 { session, .. } => {
                let mut info = session.node_info();
                if let Some(cap) = info.capacity.as_mut() {
                    cap.memory_reserved_mib = cap.memory_reserved_mib.max(self.memory_reserve_mib);
                }
                info
            }
            NodeTransport::RemoteTartV1 { hub, .. } => {
                let mut info = hub.node_info();
                if let Some(cap) = info.capacity.as_mut() {
                    cap.memory_reserved_mib = cap.memory_reserved_mib.max(self.memory_reserve_mib);
                }
                info
            }
        }
    }

    /// Underlying legacy Tart v1 [`lab_tart::NodeHub`], if this handle wraps one.
    #[must_use]
    pub fn tart_hub(&self) -> Option<Arc<lab_tart::NodeHub>> {
        match &self.transport {
            NodeTransport::RemoteTartV1 { hub, .. } => Some(hub.clone()),
            _ => None,
        }
    }

    /// Underlying Protocol v2 [`lab_node::NodeSession`], if this handle wraps one.
    #[must_use]
    pub fn v2_session(&self) -> Option<Arc<lab_node::NodeSession>> {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => Some(session.clone()),
            _ => None,
        }
    }

    /// Forcefully close any active remote WebSocket session.
    pub fn disconnect(&self, reason: &str) {
        match &self.transport {
            NodeTransport::RemoteV2 { session, .. } => session.disconnect(reason),
            NodeTransport::Local { online, .. } => online.store(false, Ordering::Release),
            NodeTransport::RemoteTartV1 { .. } => {}
        }
    }
}

/// Concurrent registry of all compute nodes (`RwLock<HashMap<NodeId, Arc<NodeHandle>>>`)
/// backed by the PostgreSQL `nodes` table (§2.2).
#[derive(Default)]
pub struct NodeRegistry {
    nodes: RwLock<HashMap<String, Arc<NodeHandle>>>,
}

impl NodeRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a node handle by its `id`.
    pub fn register(&self, handle: Arc<NodeHandle>) {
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

    /// Public [`NodeInfo`] snapshots of all remote worker nodes (for `GET /api/nodes` and
    /// [`lab_core::HostCapacity::nodes`]).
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

    /// Find an online node matching `kind`, falling back to any registered node matching `kind`.
    #[must_use]
    pub fn first_for_provider(&self, kind: ProviderKind) -> Option<Arc<NodeHandle>> {
        let all = self.list();
        all.iter()
            .find(|n| n.kind == kind && n.is_online())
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

    /// First online node supporting `os`.
    #[must_use]
    pub fn first_online_for_os(&self, os: OsFamily) -> Option<Arc<NodeHandle>> {
        self.list()
            .into_iter()
            .find(|n| n.is_online() && n.supported_os().contains(&os))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        crate::read_unpoison(&self.nodes).is_empty()
    }
}

/// Build a [`NodeRegistry`] from config and PostgreSQL `nodes` rows.
///
/// Seeds the Phase 1 local `"local"` node row when a local `LibvirtProvider` or `FakeProvider`
/// is active, seeds any statically configured `[tart]` node, and hydrates any DB-enrolled
/// Protocol v2 worker nodes.
pub async fn build_nodes(
    config: &Config,
    db: &Db,
    instance_id: &str,
) -> anyhow::Result<Arc<NodeRegistry>> {
    let (registry, _) = build_nodes_with_libvirt(config, db, instance_id).await?;
    Ok(registry)
}

/// Same as [`build_nodes`], also returning the local `LibvirtProvider` handle if connected
/// (used by live integration tests to inspect detected firmware).
pub async fn build_nodes_with_libvirt(
    config: &Config,
    db: &Db,
    instance_id: &str,
) -> anyhow::Result<(Arc<NodeRegistry>, Option<Arc<lab_libvirt::LibvirtProvider>>)> {
    let registry = Arc::new(NodeRegistry::new());
    let mut local_libvirt = None;

    if !config.libvirt_uri.is_empty() && !config.dev_fake_provider {
        let mut cfg = lab_libvirt::LibvirtConfig::new(config.data_dir.join("machines"));
        cfg.default_network = config.network.clone();
        cfg.shutdown_timeout = Duration::from_secs(config.stop_timeout_secs);
        cfg.instance_id = instance_id.to_owned();
        cfg.tc_command = config.tc_command.clone();
        if config.secure_boot_keys {
            cfg.secure_boot_keys_dir = Some(config.data_dir.join("firmware"));
        }
        match lab_libvirt::LibvirtProvider::connect(&config.libvirt_uri, cfg).await {
            Ok(p) => {
                let p = Arc::new(p);
                tracing::info!(uri = %config.libvirt_uri, "libvirt backend connected");
                db::ensure_local_node(db, ProviderKind::Libvirt, config.memory_reserve_mib).await?;
                registry.register(Arc::new(NodeHandle::local(
                    LOCAL_NODE_ID,
                    "Local host",
                    p.clone(),
                    config.memory_reserve_mib,
                )));
                local_libvirt = Some(p);
            }
            Err(e) => tracing::error!(
                uri = %config.libvirt_uri,
                error = %e,
                hint = e.hint().unwrap_or("run `labctl doctor`"),
                "libvirt backend unavailable; VMs can't be managed until this is fixed"
            ),
        }
    }

    if config.dev_fake_provider {
        tracing::warn!(
            "!!! dev_fake_provider is ON: machines are simulated in memory, nothing real is created !!!"
        );
        db::ensure_local_node(db, ProviderKind::Libvirt, config.memory_reserve_mib).await?;
        registry.register(Arc::new(NodeHandle::local(
            LOCAL_NODE_ID,
            "Local host",
            Arc::new(crate::fake::FakeProvider::new()),
            config.memory_reserve_mib,
        )));
    }

    let mut static_tart_id: Option<String> = None;
    if config.tart.enabled {
        let token_sha256 = config.tart.resolve_token_sha256()?;
        let node_id = config.tart.node_id.trim().to_owned();
        let node_name = config.tart.node_name.trim().to_owned();
        if let Some(hash) = token_sha256.as_deref() {
            db::ensure_static_node(
                db,
                &node_id,
                &node_name,
                ProviderKind::Tart,
                hash,
                Some(config.tart.max_vms),
                config.tart.memory_reserve_mib,
            )
            .await?;
        }
        let hub_cfg =
            lab_tart::NodeHubConfig::new(&node_id, &node_name, instance_id, config.tart.max_vms);
        let hub = Arc::new(lab_tart::NodeHub::new(hub_cfg));
        tracing::info!(
            node_id = %hub.node_id(),
            max_vms = hub.effective_max_vms(),
            "remote Tart Mac node backend enabled (awaiting connection on /api/node/ws)"
        );
        registry.register(Arc::new(NodeHandle::remote_tart_v1(
            node_id.clone(),
            node_name,
            hub,
            config.stop_timeout_secs,
            config.tart.memory_reserve_mib,
            config.tart.max_vms,
            token_sha256,
        )));
        static_tart_id = Some(node_id);
    }

    // Hydrate any DB-enrolled remote worker nodes as Protocol v2 NodeSessions.
    for rec in db::list_nodes(db).await? {
        if rec.id == LOCAL_NODE_ID
            || static_tart_id.as_deref() == Some(rec.id.as_str())
            || registry.get(&rec.id).is_some()
        {
            continue;
        }
        let session_cfg = lab_node::NodeSessionConfig::new(&rec.id, &rec.name, instance_id)
            .with_expected_provider(rec.provider)
            .with_max_vms(rec.max_vms)
            .with_memory_reserve_mib(rec.memory_reserve_mib);
        let session = Arc::new(lab_node::NodeSession::new(session_cfg));
        registry.register(Arc::new(NodeHandle::remote_v2(
            &rec,
            session,
            config.stop_timeout_secs,
        )));
    }

    if registry.is_empty() {
        tracing::warn!("no compute nodes are registered: creating or starting machines will fail");
    }
    Ok((registry, local_libvirt))
}
