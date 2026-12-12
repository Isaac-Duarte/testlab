//! Remote compute node status and capacity contracts (e.g. Apple Silicon Mac Tart nodes).
//!
//! Remote nodes connect outbound to `labd` over WebSocket and periodically report their
//! hardware capacity, running VM slot counts, and cached OCI images. `labd` exposes these
//! records via `GET /api/nodes` and embeds them in [`crate::HostCapacity::nodes`].

use std::fmt;

use time::OffsetDateTime;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{Job, OsFamily, ProviderKind};

/// Apple Silicon Virtualization.framework hard cap on concurrent running macOS VMs.
pub const MAX_MACOS_CONCURRENT_VMS: u32 = 2;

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

    /// Public view of a compute node (`GET /api/nodes`, `GET /api/nodes/{id}`, and
    /// [`crate::HostCapacity::nodes`]).
    #[derive(Eq)]
    pub struct NodeInfo {
        /// Configured identifier of the node, e.g. `"kvm-main"`, `"mbp-m4"`.
        pub id: String,
        /// Human-friendly display name, e.g. `"MacBook Pro"`.
        pub name: String,
        /// Backend provider driven through this node (`libvirt` or `tart`).
        pub provider: ProviderKind,
        /// CPU architecture reported by the node (e.g. `"x86_64"`, `"aarch64"`).
        #[serde(default)]
        pub arch: String,
        /// OS families this node can schedule (e.g. `["windows", "linux"]` or `["mac_os"]`).
        #[serde(default)]
        pub supported_os: Vec<OsFamily>,
        /// Current online/offline connectivity state.
        pub status: NodeStatus,
        /// When `true`, blocks new machine placements, golden builds, and archive restores.
        #[serde(default)]
        pub draining: bool,
        /// When `false`, excludes this node from automatic scheduling and explicit placements.
        #[serde(default = "crate::default_true")]
        pub schedulable: bool,
        /// Configured minimum RAM reserve (MiB) left free on this node.
        #[serde(default)]
        pub memory_reserve_mib: u64,
        /// Optional maximum concurrent VM slot limit (`None` = unlimited).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        /// Optional placement labels configured on this node.
        #[serde(default)]
        pub labels: Vec<String>,
        /// Dynamically probed feature capabilities reported by the worker.
        #[serde(default)]
        pub capabilities: NodeCapabilities,
        /// Remote node daemon version reported in its handshake, if ever connected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// Semver & protocol compatibility status relative to `labd`.
        #[serde(default)]
        pub version_status: NodeVersionStatus,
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

    /// Semver and protocol compatibility status of a worker node relative to `labd`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeVersionStatus {
        /// Worker version matches or is compatible with the current controller release.
        #[default]
        UpToDate,
        /// Worker protocol is compatible, but a newer `lab-node` release is available.
        UpdateAvailable,
        /// Worker protocol or version is incompatible and must be upgraded before scheduling.
        Incompatible,
    }

    /// `POST /api/node/join`: one-time enrollment request sent by `lab-node join`.
    #[serde(deny_unknown_fields)]
    pub struct NodeJoinRequest {
        /// Optional human-friendly display name (defaults to join token's `suggested_name` or hostname).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        /// Worker host's reported hostname.
        pub hostname: String,
        /// Compute backend hosted by this worker (`libvirt` or `tart`).
        pub provider: ProviderKind,
        /// CPU architecture string (e.g. `"x86_64"` or `"aarch64"`).
        pub arch: String,
        /// Worker daemon semver version string.
        pub node_version: String,
        /// Dynamically probed worker feature capabilities.
        #[serde(default)]
        pub capabilities: NodeCapabilities,
        /// Optional worker-local RAM reserve in MiB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
        /// Optional maximum concurrent VM slot limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        /// Optional placement labels advertised by this worker.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub labels: Vec<String>,
    }
}

api_type_no_debug! {
    /// Response of `POST /api/node/join` with the newly minted persistent node credential.
    #[derive(Eq)]
    pub struct NodeJoinResponse {
        /// Assigned node slug identifier (e.g. `"kvm-main"`).
        pub node_id: String,
        /// Persistent bearer token (`labnode_<8hex>_<secret>`), shown once.
        pub node_token: String,
        /// Outbound WebSocket URL for the worker control channel (e.g. `wss://.../api/node/ws`).
        pub ws_url: String,
        /// Required node wire protocol version.
        pub protocol_version: u32,
    }
}

impl fmt::Debug for NodeJoinResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeJoinResponse")
            .field("node_id", &self.node_id)
            .field("node_token", &"[REDACTED]")
            .field("ws_url", &self.ws_url)
            .field("protocol_version", &self.protocol_version)
            .finish()
    }
}

api_type! {
    /// `POST /api/nodes/join-tokens` (admin human session only): mint a single-use node enrollment token.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CreateJoinTokenRequest {
        /// Optional suggested node name applied if the joining worker does not override it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub suggested_name: Option<String>,
        /// Optional provider restriction (`libvirt` or `tart`) enforced at join time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub expected_provider: Option<ProviderKind>,
        /// Token lifetime in minutes (default 15).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ttl_minutes: Option<u32>,
    }

    /// Metadata for a single-use node join token (`GET /api/nodes/join-tokens`).
    #[derive(Eq)]
    pub struct NodeJoinTokenInfo {
        pub id: Uuid,
        /// Non-secret lookup prefix (`labjoin_<8hex>`).
        pub token_prefix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub suggested_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub expected_provider: Option<ProviderKind>,
        pub created_by: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub created_by_login: Option<String>,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub used_at: Option<OffsetDateTime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub used_by_node_id: Option<String>,
    }
}

api_type_no_debug! {
    /// 201 response of `POST /api/nodes/join-tokens`: metadata plus the one-time plaintext secret.
    #[derive(Eq)]
    pub struct CreateJoinTokenResponse {
        pub token: NodeJoinTokenInfo,
        /// Plaintext join token (`labjoin_<8hex>_<secret>`), shown once.
        pub secret: String,
    }
}

impl fmt::Debug for CreateJoinTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateJoinTokenResponse")
            .field("token", &self.token)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

api_type! {
    /// `PATCH /api/nodes/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateNodeRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub draining: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub schedulable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub labels: Option<Vec<String>>,
    }

    /// `POST /api/nodes/{id}/cache/warm` (admin human session only): pre-pull a golden image onto a node.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WarmCacheRequest {
        pub image_id: Uuid,
    }

    /// Response of `POST /api/nodes/{id}/cache/warm`.
    #[derive(Eq)]
    pub struct WarmCacheResponse {
        pub node_id: String,
        pub image_id: Uuid,
        pub status: String,
    }

    /// Query parameters for `DELETE /api/nodes/{id}`.
    #[derive(Default, Eq, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct DeleteNodeQuery {
        /// Force removal even if machines still reference this node (deletes those machine rows first).
        #[serde(default)]
        pub force: bool,
    }

    /// Action to apply to running VMs on a node via `POST /api/nodes/{id}/drain-vms`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum DrainNodeVmsAction {
        /// Shut down running VMs on the node.
        #[default]
        Stop,
        /// Hibernate running VMs on the node.
        Hibernate,
    }

    /// `POST /api/nodes/{id}/drain-vms` (admin human session only): stop or hibernate all running VMs on a node.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct DrainNodeVmsRequest {
        /// Action to perform (`stop` or `hibernate`, default `stop`).
        #[serde(default)]
        pub action: DrainNodeVmsAction,
        /// When `action == stop`, force power off instead of graceful guest shutdown.
        #[serde(default)]
        pub force: bool,
    }

    /// Response of `POST /api/nodes/{id}/drain-vms`.
    pub struct DrainNodeVmsResponse {
        pub node_id: String,
        pub action: DrainNodeVmsAction,
        pub jobs: Vec<Job>,
        #[serde(default)]
        pub skipped_machine_ids: Vec<Uuid>,
    }

    /// Logical content-addressed or OCI image reference replacing raw controller host paths.
    #[derive(Eq)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum ImageRef {
        /// Content-addressed golden disk or ISO managed by `labd`'s artifact store.
        Artifact {
            image_id: Uuid,
            sha256: String,
            size_bytes: u64,
            format: String,
        },
        /// OCI VM image reference (e.g. macOS Tart base image).
        Oci { reference: String },
    }

    /// Transfer mode selected by `labd` for a resumable artifact upload session.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum UploadMode {
        /// Direct-to-object-storage presigned multipart `PUT`s (e.g. Cloudflare R2).
        PresignedMultipart,
        /// Controller-proxied `LocalFS` resumable chunked `PATCH` uploads.
        Chunked,
    }

    /// Target artifact category for a resumable upload session.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum UploadPurpose {
        /// Flattened golden base image (`goldens/sha256/<hex>.qcow2`).
        Golden,
        /// Self-contained machine archive bundle (`archives/<id>.tar`).
        Archive,
        /// Installer or driver ISO image (`library/sha256/<hex>.iso`).
        Iso,
        /// Software pack installer artifact (`packs/sha256/<hex>`).
        PackArtifact,
    }

    /// Request body for starting a resumable multipart/chunked upload session.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct StartUploadRequest {
        pub purpose: UploadPurpose,
        /// Scoped upload grant ID issued by `labd` for node-initiated uploads (`MakeImage`, archives).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub grant_id: Option<Uuid>,
        /// Target catalog entry ID for admin ISO uploads (`purpose == iso`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub catalog_id: Option<String>,
        /// Target software pack ID for pack artifact uploads (`purpose == pack_artifact`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pack_id: Option<Uuid>,
        /// Optional pack profile ID for profile-scoped artifact overrides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        /// Target OS family for pack artifact uploads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os: Option<OsFamily>,
        /// Original filename metadata (e.g. `"installer.msi"` or `"win11.iso"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub file_name: Option<String>,
        /// Exact total byte length of the artifact to upload.
        pub size_bytes: u64,
        /// Expected lowercase hex SHA-256 digest, when already computed before upload start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub sha256: Option<String>,
    }

    /// Response returned when a resumable upload session is created.
    #[derive(Eq)]
    pub struct StartUploadResponse {
        pub upload_id: Uuid,
        pub mode: UploadMode,
        /// Fixed uniform part/chunk size in bytes (64 MiB).
        pub part_size_bytes: u64,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
    }

    /// `POST .../uploads/{upload_id}/parts`: request short-lived presigned `UploadPart` URLs.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct SignPartsRequest {
        /// 1-based multipart part numbers (`1..=10000`).
        pub part_numbers: Vec<u32>,
    }
}

api_type_no_debug! {
    /// One presigned multipart `UploadPart` URL returned by [`SignPartsResponse`].
    #[derive(Eq)]
    pub struct SignedPartUrl {
        pub part_number: u32,
        pub url: String,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
    }
}

impl fmt::Debug for SignedPartUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedPartUrl")
            .field("part_number", &self.part_number)
            .field("url", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

api_type! {
    /// Response of `POST .../uploads/{upload_id}/parts`.
    #[derive(Eq)]
    pub struct SignPartsResponse {
        pub parts: Vec<SignedPartUrl>,
    }

    /// One completed multipart upload part (`part_number` + response `ETag`).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CompletedPart {
        pub part_number: u32,
        pub etag: String,
    }

    /// `POST .../uploads/{upload_id}/complete`: finalize and promote a completed upload.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CompleteUploadRequest {
        /// Full-object lowercase hex SHA-256 digest computed over the uploaded bytes.
        pub sha256: String,
        /// Ordered list of uploaded part `ETag` records (required for `presigned_multipart`; omitted for `chunked`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<CompletedPart>>", optional)]
        pub parts: Vec<CompletedPart>,
    }
}

/// Node-local seed ISO payload (cloud-init YAML or Windows unattend XML) generated on a worker node.
///
/// [`fmt::Debug`] deliberately redacts file contents so plaintext guest passwords are never logged.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeedSpec {
    /// ISO 9660 volume label (e.g. `"cidata"` or `"OEMDRV"`).
    pub volume_label: String,
    /// `(relative_path, raw_bytes)` entries to write into the ephemeral seed ISO.
    pub files: Vec<(String, Vec<u8>)>,
}

impl fmt::Debug for SeedSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.files.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("SeedSpec")
            .field("volume_label", &self.volume_label)
            .field("files", &names)
            .finish()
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
            arch: "aarch64".into(),
            supported_os: vec![OsFamily::MacOs],
            status: NodeStatus::Online,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 8_192,
            max_vms: Some(1),
            labels: vec!["apple-silicon".into()],
            capabilities: NodeCapabilities::default(),
            version: Some("0.1.0".into()),
            version_status: NodeVersionStatus::UpToDate,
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

    #[test]
    fn seed_spec_debug_redacts_file_contents() {
        let spec = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![("user-data".into(), b"super-secret-password".to_vec())],
        };
        let rendered = format!("{spec:?}");
        assert!(rendered.contains("cidata"));
        assert!(rendered.contains("user-data"));
        assert!(!rendered.contains("super-secret-password"));
    }

    #[test]
    fn multi_node_and_upload_types_roundtrip_json() {
        let status = NodeVersionStatus::UpdateAvailable;
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            "\"update_available\""
        );

        let image_ref = ImageRef::Artifact {
            image_id: Uuid::nil(),
            sha256: "a".repeat(64),
            size_bytes: 1_024,
            format: "qcow2".into(),
        };
        let json = serde_json::to_string(&image_ref).unwrap();
        assert!(json.contains("\"kind\":\"artifact\""));
        assert_eq!(serde_json::from_str::<ImageRef>(&json).unwrap(), image_ref);

        let oci = ImageRef::Oci {
            reference: "ghcr.io/example/macos:latest".into(),
        };
        let oci_json = serde_json::to_string(&oci).unwrap();
        assert!(oci_json.contains("\"kind\":\"oci\""));
        assert_eq!(serde_json::from_str::<ImageRef>(&oci_json).unwrap(), oci);

        let start_resp = StartUploadResponse {
            upload_id: Uuid::nil(),
            mode: UploadMode::PresignedMultipart,
            part_size_bytes: 64 * 1024 * 1024,
            expires_at: OffsetDateTime::UNIX_EPOCH,
        };
        let resp_json = serde_json::to_string(&start_resp).unwrap();
        assert!(resp_json.contains("\"mode\":\"presigned_multipart\""));
        assert_eq!(
            serde_json::from_str::<StartUploadResponse>(&resp_json).unwrap(),
            start_resp
        );
    }
}
