//! Remote compute node status and capacity contracts (e.g. Apple Silicon Mac Tart nodes).
//!
//! Remote nodes connect outbound to `labd` over WebSocket and periodically report their
//! hardware capacity, running VM slot counts, and cached OCI images. `labd` exposes these
//! records via `GET /api/nodes` and embeds them in [`crate::HostCapacity::nodes`].

use time::OffsetDateTime;

use crate::ProviderKind;

api_type! {
    /// Connectivity state of a configured remote compute node.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeStatus {
        /// Connected over WebSocket and passing heartbeat liveness checks.
        Online,
        /// Disconnected or timed out; existing machines are preserved until it reconnects.
        Offline,
    }

    /// Feature capabilities probed dynamically by a worker node and reported in `Hello`/`Heartbeat`.
    #[derive(Eq, Default)]
    pub struct NodeCapabilities {
        /// Node can take internal/live snapshots of running VMs.
        #[serde(default)]
        pub live_snapshots: bool,
        /// Node supports VM hibernation (`managedSave` / suspend-to-disk).
        #[serde(default)]
        pub hibernate: bool,
        /// Node supports injecting keyboard scancodes (`Provider::send_key`).
        #[serde(default)]
        pub send_key: bool,
        /// Node supports injecting pointer/mouse events (`Provider::send_mouse`).
        #[serde(default)]
        pub send_mouse: bool,
        /// Node supports disconnecting a VM NIC (`NetworkMode::Offline`).
        #[serde(default)]
        pub net_offline: bool,
        /// Node supports L2-isolated VM groups (`NetworkMode::Isolated`).
        #[serde(default)]
        pub net_isolated: bool,
        /// Node can shape VM traffic with Linux `tc` (probed via `/proc/self/status` `CAP_NET_ADMIN`).
        #[serde(default)]
        pub net_slow_tc: bool,
        /// Node supports flattening a VM disk into a standalone base image (`MakeImage`).
        #[serde(default)]
        pub flatten_disk: bool,
        /// Node supports exporting and importing VM archives.
        #[serde(default)]
        pub archive_export: bool,
        /// Node reports live per-domain CPU and memory statistics (`Provider::domain_stats`).
        #[serde(default)]
        pub domain_stats: bool,
    }

    /// Live hardware capacity and VM slot usage reported by a remote compute node.
    #[derive(Eq)]
    pub struct NodeCapacity {
        /// Hostname reported by the remote node, e.g. `"macbook-pro.local"`.
        pub hostname: String,
        /// Total physical RAM in MiB.
        pub memory_total_mib: u64,
        /// Available RAM in MiB (`free + inactive + speculative` on macOS).
        pub memory_available_mib: u64,
        /// RAM held back for the remote node's own OS and non-lab workloads, in MiB.
        pub memory_reserved_mib: u64,
        /// Total capacity of the filesystem holding VM images, in GiB.
        pub disk_total_gib: u64,
        /// Free space on the filesystem holding VM images, in GiB.
        pub disk_free_gib: u64,
        /// Logical CPU count on the remote node.
        pub cpu_threads: u32,
        /// Effective maximum concurrent VMs allowed on this node (at most 2 for macOS on Apple Silicon).
        pub max_vms: u32,
        /// Number of currently running VMs observed on this node.
        pub running_vms: u32,
        /// Base OCI images currently cached locally on the node (e.g. `"ghcr.io/cirruslabs/macos-tahoe-base:latest"`).
        #[serde(default)]
        pub cached_images: Vec<String>,
    }

    /// Public view of a configured remote compute node (`GET /api/nodes` and [`crate::HostCapacity::nodes`]).
    #[derive(Eq)]
    pub struct NodeInfo {
        /// Configured identifier of the node, e.g. `"mac-node"`.
        pub id: String,
        /// Human-friendly display name, e.g. `"MacBook Pro"`.
        pub name: String,
        /// Backend provider driven through this node (e.g. `tart`).
        pub provider: ProviderKind,
        /// Current online/offline connectivity state.
        pub status: NodeStatus,
        /// Remote node daemon version reported in its handshake, if ever connected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// Last time `labd` received a handshake, heartbeat, or frame from this node (UTC).
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub last_seen_at: Option<OffsetDateTime>,
        /// Latest hardware capacity snapshot reported by the node (omitted while never connected).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub capacity: Option<NodeCapacity>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostCapacity, OsFamily, Resources, SizePreset};

    #[test]
    fn node_info_roundtrips_json() {
        let info = NodeInfo {
            id: "mac-node".into(),
            name: "MacBook Pro".into(),
            provider: ProviderKind::Tart,
            status: NodeStatus::Online,
            version: Some("0.1.0".into()),
            last_seen_at: Some(OffsetDateTime::UNIX_EPOCH),
            capacity: Some(NodeCapacity {
                hostname: "macbook.local".into(),
                memory_total_mib: 49_152,
                memory_available_mib: 32_768,
                memory_reserved_mib: 8_192,
                disk_total_gib: 1000,
                disk_free_gib: 420,
                cpu_threads: 14,
                max_vms: 1,
                running_vms: 0,
                cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
            }),
        };

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"status\":\"online\""));
        let decoded: NodeInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, info);
    }

    #[test]
    fn host_capacity_defaults_empty_nodes() {
        let json = r#"{
            "hostname": "labhost",
            "memory_total_mib": 65536,
            "memory_available_mib": 40000,
            "memory_reserved_mib": 8192,
            "disk_total_gib": 2000,
            "disk_free_gib": 1000,
            "cpu_threads": 16
        }"#;
        let cap: HostCapacity = serde_json::from_str(json).unwrap();
        assert!(cap.nodes.is_empty());
        assert!(cap.storage.is_empty());
    }

    #[test]
    fn node_capabilities_defaults_and_roundtrips_json() {
        let empty: NodeCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, NodeCapabilities::default());
        assert!(!empty.live_snapshots);
        assert!(!empty.net_slow_tc);

        let kvm = NodeCapabilities {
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
        };
        let json = serde_json::to_string(&kvm).unwrap();
        let decoded: NodeCapabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, kvm);
    }

    #[test]
    fn macos_resource_presets_match_spec() {
        assert_eq!(
            Resources::preset(&SizePreset::Small, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 50,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Medium, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 6,
                memory_mib: 12_288,
                disk_gib: 64,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Large, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 8,
                memory_mib: 16_384,
                disk_gib: 80,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Custom, &OsFamily::MacOs),
            None
        );
    }
}
