//! Versioned Protocol v2 wire types shared between `labd` and all compute worker nodes
//! (Linux KVM/libvirt and Apple Silicon macOS Tart).
//!
//! Control messages travel on WebSocket text frames ([`NodeMessage`]). High-throughput byte
//! streams (console VNC/RDP/SSH tunnels and guest file push/pull transfers) travel on zero-copy
//! binary frames ([`WsFrame::Binary`]) prefixed with a 4-byte big-endian `stream_id`
//! ([`encode_stream_frame`] / [`decode_stream_frame`]) and bounded by [`MAX_STREAM_CHUNK_BYTES`]
//! (64 KiB) plus per-stream credit flow control ([`NodeMessage::StreamCredit`]).

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use bytes::{BufMut as _, Bytes, BytesMut};
use lab_core::{
    CdromSlot, CloneSpec, ConsoleEndpoint, ConsoleProtocol, CreateSpec, DiscoveredMachine,
    DisplayGeometry, DomainSample, EvictCacheResponse, ExecOutput, GuestActRequest,
    GuestActResponse, KeyChordStep, LabError, MachineExport, MachineHardwareConfig, MachineState,
    MouseStep, NetworkPlan, NicInfo, NodeCapacity, NodeDoctorResponse, OsFamily, ProviderKind,
    Resources, Snapshot,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Current wire protocol version exchanged in `Hello` / `Welcome`.
pub const PROTOCOL_VERSION: u32 = 2;

/// Minimum wire protocol version accepted for `update_only` version-skew recovery sessions.
pub const MIN_UPDATE_PROTOCOL_VERSION: u32 = 2;

/// Maximum raw payload size per binary WebSocket stream frame (64 KiB).
pub const MAX_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Default per-stream credit window (2 MiB) limiting in-flight bytes per multiplexed stream.
pub const DEFAULT_STREAM_CREDIT_WINDOW: u32 = 2 * 1024 * 1024;

/// Default fixed chunk/part size for artifact uploads (64 MiB — R2 uniform-part & CF-Free safe).
pub const DEFAULT_ARTIFACT_CHUNK_BYTES: u64 = 64 * 1024 * 1024;

/// Default maximum bytes streamed for a [`StreamTarget::PullFile`] (64 MiB).
pub const DEFAULT_MAX_PULL_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Default maximum bytes streamed for a [`StreamTarget::Screenshot`] (32 MiB).
pub const DEFAULT_MAX_SCREENSHOT_BYTES: u64 = 32 * 1024 * 1024;

/// Interval between node heartbeats and WebSocket pings (below 100s proxy/NAT idle timeouts).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum idle duration without any inbound frame before tearing down a stalled session
/// (enforced identically on both server and worker node).
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(75);

/// Maximum duration allowed for the initial `Hello` / `Welcome` handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Default accept timeout for an ephemeral loopback console `TcpBridge` listener.
pub const TCP_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(75);

/// Transport-agnostic WebSocket frame enum using zero-copy [`Bytes`] for binary payloads,
/// decoupling `NodeSession` and `NodeClient` from `axum` and `tokio-tungstenite`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    /// UTF-8 JSON control message ([`NodeMessage`]).
    Text(String),
    /// Multiplexed binary stream frame (`[stream_id: u32 BE][payload]`).
    Binary(Bytes),
    /// WebSocket ping control frame.
    Ping(Bytes),
    /// WebSocket pong control frame.
    Pong(Bytes),
    /// WebSocket close frame with optional reason text.
    Close(Option<String>),
}

pub use lab_core::{ApplyUpdateAck, NodeCapabilities, StagedUpdateInfo, WorkerUpdateBootReport};

/// Machine-readable error category sent across the node wire protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    NotFound,
    Invalid,
    Forbidden,
    Capacity,
    Conflict,
    Unsupported,
    Backend,
    Timeout,
    Cancelled,
}

/// Structured error returned by remote RPCs and stream operations, mapping losslessly to and
/// from [`LabError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: RpcErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl RpcError {
    /// Construct an [`RpcError`] with an explicit category, message, and optional hint.
    pub fn new(code: RpcErrorCode, message: impl Into<String>, hint: Option<&str>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }

    pub fn not_found(what: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::NotFound, what, None)
    }

    pub fn invalid(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Invalid, message, hint)
    }

    pub fn forbidden(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Forbidden, message, hint)
    }

    pub fn capacity(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Capacity, message, hint)
    }

    pub fn conflict(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Conflict, message, hint)
    }

    pub fn unsupported(action: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Unsupported, action, hint)
    }

    pub fn backend(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Backend, message, hint)
    }

    pub fn timeout(message: impl Into<String>, hint: Option<&str>) -> Self {
        Self::new(RpcErrorCode::Timeout, message, hint)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::Cancelled, message, None)
    }

    /// Convert this wire error back into a domain [`LabError`].
    pub fn into_lab_error(self) -> LabError {
        match self.code {
            RpcErrorCode::NotFound => LabError::NotFound { what: self.message },
            RpcErrorCode::Invalid => LabError::Invalid {
                message: self.message,
                hint: self.hint,
                field: None,
            },
            RpcErrorCode::Forbidden => LabError::Forbidden {
                message: self.message,
                hint: self.hint,
            },
            RpcErrorCode::Capacity => LabError::Capacity {
                message: self.message,
                hint: self.hint,
            },
            RpcErrorCode::Conflict => LabError::Conflict {
                message: self.message,
                hint: self.hint,
            },
            RpcErrorCode::Unsupported => LabError::Unsupported {
                action: self.message,
                hint: self.hint,
            },
            RpcErrorCode::Backend | RpcErrorCode::Timeout | RpcErrorCode::Cancelled => {
                LabError::Backend {
                    message: self.message,
                    hint: self.hint,
                }
            }
        }
    }
}

impl From<&LabError> for RpcError {
    fn from(e: &LabError) -> Self {
        match e {
            LabError::NotFound { what } => Self::not_found(what.clone()),
            LabError::Invalid { message, hint, .. } => {
                Self::invalid(message.clone(), hint.as_deref())
            }
            LabError::Capacity { message, hint } => {
                Self::capacity(message.clone(), hint.as_deref())
            }
            LabError::Conflict { message, hint } => {
                Self::conflict(message.clone(), hint.as_deref())
            }
            LabError::Unsupported { action, hint } => {
                Self::unsupported(action.clone(), hint.as_deref())
            }
            LabError::Backend { message, hint } => Self::backend(message.clone(), hint.as_deref()),
            LabError::Unauthenticated { hint } => {
                Self::backend("Remote node authentication error", Some(hint))
            }
            LabError::Forbidden { message, hint } => {
                Self::forbidden(message.clone(), hint.as_deref())
            }
            LabError::Other(err) => Self::backend(err.to_string(), None),
        }
    }
}

impl From<LabError> for RpcError {
    fn from(e: LabError) -> Self {
        Self::from(&e)
    }
}

impl From<RpcError> for LabError {
    fn from(e: RpcError) -> Self {
        e.into_lab_error()
    }
}

/// Content-addressed or OCI logical image reference sent in [`RemoteCreateSpec`] and
/// [`NodeRpcOp::EnsureImage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Transitional host path reference used when bridging [`CreateSpec`] prior to Phase 3.
    LocalPath { path: String },
}

/// Node-local seed ISO payload (cloud-init YAML or Windows unattend XML) generated on the worker.
///
/// [`fmt::Debug`] deliberately redacts file contents so plaintext guest passwords are never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedSpec {
    pub volume_label: String,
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

impl Drop for SeedSpec {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        for (_, contents) in &mut self.files {
            contents.zeroize();
        }
    }
}

/// Distributed machine creation specification replacing raw controller host paths with logical
/// [`ImageRef`]s and an optional node-local [`SeedSpec`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCreateSpec {
    pub backend_name: String,
    pub os: OsFamily,
    pub os_variant: String,
    pub resources: Resources,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_image: Option<ImageRef>,
    #[serde(default)]
    pub install_media: Vec<ImageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<SeedSpec>,
    pub network: String,
    #[serde(default)]
    pub hardware: MachineHardwareConfig,
}

impl RemoteCreateSpec {
    /// Bridge a legacy [`CreateSpec`] into a [`RemoteCreateSpec`].
    pub fn from_create_spec(spec: &CreateSpec, provider: ProviderKind) -> Self {
        let base_image = spec.base_image.as_ref().map(|b| match provider {
            ProviderKind::Tart => ImageRef::Oci {
                reference: b.clone(),
            },
            _ => ImageRef::LocalPath { path: b.clone() },
        });
        let install_media = spec
            .install_media
            .iter()
            .map(|p| ImageRef::LocalPath { path: p.clone() })
            .collect();
        Self {
            backend_name: spec.backend_name.clone(),
            os: spec.os,
            os_variant: spec.os_variant.clone(),
            resources: spec.resources.clone(),
            base_image,
            install_media,
            seed: None,
            network: spec.network.clone(),
            hardware: spec.hardware.clone(),
        }
    }

    /// Convert back to a local [`CreateSpec`] when all image refs are direct (`Oci`/`LocalPath`).
    pub fn try_into_local_create_spec(&self) -> Result<CreateSpec, RpcError> {
        let base_image = match &self.base_image {
            None => None,
            Some(ImageRef::Oci { reference }) => Some(reference.clone()),
            Some(ImageRef::LocalPath { path }) => Some(path.clone()),
            Some(ImageRef::Artifact { sha256, .. }) => {
                return Err(RpcError::unsupported(
                    format!("Resolving content-addressed base image {sha256}"),
                    Some("Configure a node artifact cache handler for ImageRef::Artifact."),
                ));
            }
        };
        let mut install_media = Vec::with_capacity(self.install_media.len());
        for media in &self.install_media {
            match media {
                ImageRef::LocalPath { path } => install_media.push(path.clone()),
                ImageRef::Oci { reference } => install_media.push(reference.clone()),
                ImageRef::Artifact { sha256, .. } => {
                    return Err(RpcError::unsupported(
                        format!("Resolving content-addressed install media {sha256}"),
                        Some("Configure a node artifact cache handler for ImageRef::Artifact."),
                    ));
                }
            }
        }
        Ok(CreateSpec {
            backend_name: self.backend_name.clone(),
            os: self.os,
            os_variant: self.os_variant.clone(),
            resources: self.resources.clone(),
            base_image,
            install_media,
            network: self.network.clone(),
            hardware: self.hardware.clone(),
        })
    }
}

/// Scoped controller-issued upload grant for `FlattenAndUpload` and `ExportAndUpload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadGrant {
    pub grant_id: String,
    pub max_bytes: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// Content-addressed artifact descriptor for `ImportFromArtifact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Result returned after a worker finishes uploading a flattened disk or archive bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadedArtifact {
    pub upload_id: String,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<MachineExport>,
}

/// SSRF-safe target of a multiplexed binary WebSocket stream opened by `labd`.
///
/// Security invariant (§3.3): `labd` never sends an arbitrary `(host, port)`. For
/// [`StreamTarget::Console`], the worker verifies VM ownership and resolves the authoritative
/// local graphics socket or live guest IP/port directly from its own hypervisor state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamTarget {
    /// Console TCP relay (VNC, SPICE, RDP, or SSH).
    Console {
        backend_ref: String,
        protocol: ConsoleProtocol,
    },
    /// Host-to-guest file transfer (`labd` streams binary chunks -> `StreamFin` -> node writes to guest).
    PushFile {
        backend_ref: String,
        guest_path: String,
        size_bytes: u64,
    },
    /// Guest-to-host file transfer (node reads from guest -> streams binary chunks up to `max_bytes` -> `StreamClose`).
    PullFile {
        backend_ref: String,
        guest_path: String,
        max_bytes: u64,
    },
    /// Raw binary framebuffer screenshot capture (node captures PNG -> streams 64 KiB binary chunks -> `StreamClose`).
    Screenshot { backend_ref: String },
}

/// Remote procedure calls dispatched from `labd` to a compute worker node (full `Provider` parity).
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NodeRpcOp {
    // Discovery & stats
    List,
    State {
        backend_ref: String,
    },
    Claim {
        backend_ref: String,
    },
    DomainStats,

    // Lifecycle
    Create {
        spec: RemoteCreateSpec,
    },
    Clone {
        spec: CloneSpec,
    },
    Start {
        backend_ref: String,
    },
    Stop {
        backend_ref: String,
        force: bool,
        timeout_secs: u64,
    },
    Hibernate {
        backend_ref: String,
    },
    Reboot {
        backend_ref: String,
    },
    Delete {
        backend_ref: String,
    },
    Resize {
        backend_ref: String,
        resources: Resources,
    },

    // Snapshots
    Snapshots {
        backend_ref: String,
    },
    Snapshot {
        backend_ref: String,
        name: String,
        description: String,
    },
    Revert {
        backend_ref: String,
        name: String,
    },
    DeleteSnapshot {
        backend_ref: String,
        name: String,
    },

    // Guest & input
    IpAddress {
        backend_ref: String,
    },
    GuestPing {
        backend_ref: String,
    },
    SyncTime {
        backend_ref: String,
    },
    Exec {
        backend_ref: String,
        program: String,
        args: Vec<String>,
        timeout_secs: u64,
    },
    Screenshot {
        backend_ref: String,
    },
    SendKey {
        backend_ref: String,
        keycodes: Vec<u32>,
    },
    SendKeySequence {
        backend_ref: String,
        steps: Vec<KeyChordStep>,
        #[serde(default)]
        default_delay_ms: u32,
    },
    SendMouseSequence {
        backend_ref: String,
        steps: Vec<MouseStep>,
    },
    DisplayGeometry {
        backend_ref: String,
    },
    ReleaseAllInputs {
        backend_ref: String,
    },
    ExecuteGuestAct {
        backend_ref: String,
        req: GuestActRequest,
    },

    // Consoles (logical endpoints only; TcpBridge binds lazily on connect)
    Consoles {
        backend_ref: String,
    },

    // Networking
    Nic {
        backend_ref: String,
    },
    ApplyNetwork {
        backend_ref: String,
        plan: NetworkPlan,
    },

    // Optical media (CD-ROM)
    ListMedia {
        backend_ref: String,
    },
    AttachMedia {
        backend_ref: String,
        media: ImageRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dev: Option<String>,
    },
    EjectMedia {
        backend_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dev: Option<String>,
    },

    // Artifacts & archives
    EnsureImage {
        image: ImageRef,
    },
    EvictImage {
        sha256: String,
    },
    EvictCache {
        #[serde(default)]
        sha256s: Vec<String>,
        #[serde(default)]
        all_unused: bool,
    },
    /// Run host diagnostics (`lab-node doctor`) on the remote worker node.
    Doctor,
    FlattenAndUpload {
        backend_ref: String,
        upload: UploadGrant,
    },
    ExportAndUpload {
        backend_ref: String,
        upload: UploadGrant,
    },
    ImportFromArtifact {
        export: MachineExport,
        artifact: ArtifactRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_image: Option<ImageRef>,
    },
    ExportSize {
        backend_ref: String,
    },
    RemoveExported {
        backend_ref: String,
    },
    DiscardExport {
        export: MachineExport,
    },

    // Remote worker binary self-update (strictly `target > current`; no wire downgrade flag)
    /// Download and cryptographically verify a target `lab-node` binary into staging.
    StageUpdate {
        update_id: Uuid,
        target_version: String,
        #[serde(default)]
        retry_failed: bool,
    },
    /// Atomically swap the verified staged binary and schedule worker service restart.
    ApplyUpdate {
        update_id: Uuid,
        target_version: String,
        expected_sha256: String,
        restart_delay_ms: u64,
    },
    /// Confirm Level 2 verification succeeded so rollback backups can be removed.
    ConfirmUpdate {
        update_id: Uuid,
    },
    /// Immediately restore `.lab-node.prev` after a failed Level 2 verification.
    RollbackUpdate {
        update_id: Uuid,
        reason: String,
    },
}

impl NodeRpcOp {
    /// Stable operation name safe for structured logging (never includes secrets or argv).
    pub const fn op_name(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::State { .. } => "state",
            Self::Claim { .. } => "claim",
            Self::DomainStats => "domain_stats",
            Self::Create { .. } => "create",
            Self::Clone { .. } => "clone",
            Self::Start { .. } => "start",
            Self::Stop { .. } => "stop",
            Self::Hibernate { .. } => "hibernate",
            Self::Reboot { .. } => "reboot",
            Self::Delete { .. } => "delete",
            Self::Resize { .. } => "resize",
            Self::Snapshots { .. } => "snapshots",
            Self::Snapshot { .. } => "snapshot",
            Self::Revert { .. } => "revert",
            Self::DeleteSnapshot { .. } => "delete_snapshot",
            Self::IpAddress { .. } => "ip_address",
            Self::GuestPing { .. } => "guest_ping",
            Self::SyncTime { .. } => "sync_time",
            Self::Exec { .. } => "exec",
            Self::Screenshot { .. } => "screenshot",
            Self::SendKey { .. } => "send_key",
            Self::SendKeySequence { .. } => "send_key_sequence",
            Self::SendMouseSequence { .. } => "send_mouse_sequence",
            Self::DisplayGeometry { .. } => "display_geometry",
            Self::ReleaseAllInputs { .. } => "release_all_inputs",
            Self::ExecuteGuestAct { .. } => "execute_guest_act",
            Self::Consoles { .. } => "consoles",
            Self::Nic { .. } => "nic",
            Self::ApplyNetwork { .. } => "apply_network",
            Self::ListMedia { .. } => "list_media",
            Self::AttachMedia { .. } => "attach_media",
            Self::EjectMedia { .. } => "eject_media",
            Self::EnsureImage { .. } => "ensure_image",
            Self::EvictImage { .. } => "evict_image",
            Self::EvictCache { .. } => "evict_cache",
            Self::Doctor => "doctor",
            Self::FlattenAndUpload { .. } => "flatten_and_upload",
            Self::ExportAndUpload { .. } => "export_and_upload",
            Self::ImportFromArtifact { .. } => "import_from_artifact",
            Self::ExportSize { .. } => "export_size",
            Self::RemoveExported { .. } => "remove_exported",
            Self::DiscardExport { .. } => "discard_export",
            Self::StageUpdate { .. } => "stage_update",
            Self::ApplyUpdate { .. } => "apply_update",
            Self::ConfirmUpdate { .. } => "confirm_update",
            Self::RollbackUpdate { .. } => "rollback_update",
        }
    }

    /// Returns `true` when this RPC is permitted during an `update_only` version-skew recovery
    /// session (or while a node is quiescing for an update restart).
    pub const fn allowed_in_update_only(&self) -> bool {
        matches!(
            self,
            Self::StageUpdate { .. }
                | Self::ApplyUpdate { .. }
                | Self::ConfirmUpdate { .. }
                | Self::RollbackUpdate { .. }
                | Self::Doctor
        )
    }

    /// Target machine backend reference if this op addresses a single machine.
    pub fn backend_ref(&self) -> Option<&str> {
        match self {
            Self::State { backend_ref }
            | Self::Claim { backend_ref }
            | Self::Start { backend_ref }
            | Self::Stop { backend_ref, .. }
            | Self::Hibernate { backend_ref }
            | Self::Reboot { backend_ref }
            | Self::Delete { backend_ref }
            | Self::Resize { backend_ref, .. }
            | Self::Snapshots { backend_ref }
            | Self::Snapshot { backend_ref, .. }
            | Self::Revert { backend_ref, .. }
            | Self::DeleteSnapshot { backend_ref, .. }
            | Self::IpAddress { backend_ref }
            | Self::GuestPing { backend_ref }
            | Self::SyncTime { backend_ref }
            | Self::Exec { backend_ref, .. }
            | Self::Screenshot { backend_ref }
            | Self::SendKey { backend_ref, .. }
            | Self::SendKeySequence { backend_ref, .. }
            | Self::SendMouseSequence { backend_ref, .. }
            | Self::DisplayGeometry { backend_ref }
            | Self::ReleaseAllInputs { backend_ref }
            | Self::ExecuteGuestAct { backend_ref, .. }
            | Self::Consoles { backend_ref }
            | Self::Nic { backend_ref }
            | Self::ApplyNetwork { backend_ref, .. }
            | Self::ListMedia { backend_ref }
            | Self::AttachMedia { backend_ref, .. }
            | Self::EjectMedia { backend_ref, .. }
            | Self::FlattenAndUpload { backend_ref, .. }
            | Self::ExportAndUpload { backend_ref, .. }
            | Self::ExportSize { backend_ref }
            | Self::RemoveExported { backend_ref } => Some(backend_ref),
            Self::Create { spec } => Some(&spec.backend_name),
            Self::Clone { spec } => Some(&spec.target_backend_name),
            Self::ImportFromArtifact { export, .. } | Self::DiscardExport { export } => {
                Some(&export.backend_ref)
            }
            Self::List
            | Self::DomainStats
            | Self::EnsureImage { .. }
            | Self::EvictImage { .. }
            | Self::EvictCache { .. }
            | Self::Doctor
            | Self::StageUpdate { .. }
            | Self::ApplyUpdate { .. }
            | Self::ConfirmUpdate { .. }
            | Self::RollbackUpdate { .. } => None,
        }
    }
}

impl fmt::Debug for NodeRpcOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact Exec argv, keyboard input payloads, GuestAct steps, and SeedSpec contents (§8.2).
        match self {
            Self::Exec {
                backend_ref,
                program,
                timeout_secs,
                ..
            } => f
                .debug_struct("Exec")
                .field("backend_ref", backend_ref)
                .field("program", program)
                .field("args", &"<redacted>")
                .field("timeout_secs", timeout_secs)
                .finish(),
            Self::SendKey {
                backend_ref,
                keycodes,
            } => f
                .debug_struct("SendKey")
                .field("backend_ref", backend_ref)
                .field("key_count", &keycodes.len())
                .field("keycodes", &"<redacted>")
                .finish(),
            Self::SendKeySequence {
                backend_ref,
                steps,
                default_delay_ms,
            } => f
                .debug_struct("SendKeySequence")
                .field("backend_ref", backend_ref)
                .field("step_count", &steps.len())
                .field("default_delay_ms", default_delay_ms)
                .field("steps", &"<redacted>")
                .finish(),
            Self::ExecuteGuestAct { backend_ref, req } => f
                .debug_struct("ExecuteGuestAct")
                .field("backend_ref", backend_ref)
                .field("step_count", &req.steps.len())
                .field("include_screenshot", &req.include_screenshot)
                .field("steps", &"<redacted>")
                .finish(),
            other => f
                .debug_struct("NodeRpcOp")
                .field("op", &other.op_name())
                .field("backend_ref", &other.backend_ref())
                .finish(),
        }
    }
}

/// Successful payload returned by a [`NodeRpcOp`].
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum NodeRpcResult {
    Unit,
    String(String),
    OptString(Option<String>),
    Bool(bool),
    U64(u64),
    /// Binary payload (e.g. legacy PNG screenshot), base64-encoded inside JSON.
    Bytes(#[serde(with = "base64_bytes")] Vec<u8>),
    MachineState(MachineState),
    Machines(Vec<DiscoveredMachine>),
    DomainStats(HashMap<String, DomainSample>),
    Snapshots(Vec<Snapshot>),
    Consoles(Vec<ConsoleEndpoint>),
    Nic(NicInfo),
    Exec(ExecOutput),
    Uploaded(UploadedArtifact),
    DisplayGeometry(DisplayGeometry),
    GuestAct(GuestActResponse),
    MediaSlots(Vec<CdromSlot>),
    MediaSlot(CdromSlot),
    Doctor(NodeDoctorResponse),
    EvictCache(EvictCacheResponse),
    UpdateStaged(StagedUpdateInfo),
    UpdateApplying(ApplyUpdateAck),
}

impl fmt::Debug for NodeRpcResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact Exec stdout/stderr, ConsoleEndpoint passwords, and raw screenshot payloads (§8.2).
        match self {
            Self::Unit => f.write_str("Unit"),
            Self::String(s) => f.debug_tuple("String").field(s).finish(),
            Self::OptString(s) => f.debug_tuple("OptString").field(s).finish(),
            Self::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            Self::U64(n) => f.debug_tuple("U64").field(n).finish(),
            Self::Bytes(b) => f.debug_struct("Bytes").field("len", &b.len()).finish(),
            Self::MachineState(s) => f.debug_tuple("MachineState").field(s).finish(),
            Self::Machines(m) => f.debug_struct("Machines").field("count", &m.len()).finish(),
            Self::DomainStats(s) => f
                .debug_struct("DomainStats")
                .field("count", &s.len())
                .finish(),
            Self::Snapshots(s) => f
                .debug_struct("Snapshots")
                .field("count", &s.len())
                .finish(),
            Self::Consoles(c) => f.debug_struct("Consoles").field("count", &c.len()).finish(),
            Self::Nic(n) => f.debug_tuple("Nic").field(n).finish(),
            Self::Exec(e) => f
                .debug_struct("Exec")
                .field("exit_code", &e.exit_code)
                .field("stdout_len", &e.stdout.len())
                .field("stderr_len", &e.stderr.len())
                .finish(),
            Self::Uploaded(u) => f.debug_tuple("Uploaded").field(u).finish(),
            Self::DisplayGeometry(g) => f.debug_tuple("DisplayGeometry").field(g).finish(),
            Self::GuestAct(r) => f
                .debug_struct("GuestAct")
                .field("steps_executed", &r.steps_executed)
                .field("failed_step", &r.failed_step)
                .field("has_screenshot", &r.screenshot_base64.is_some())
                .finish(),
            Self::MediaSlots(slots) => f
                .debug_struct("MediaSlots")
                .field("count", &slots.len())
                .finish(),
            Self::MediaSlot(slot) => f.debug_tuple("MediaSlot").field(slot).finish(),
            Self::Doctor(report) => f
                .debug_struct("Doctor")
                .field("exit_code", &report.exit_code)
                .field("check_count", &report.checks.len())
                .finish(),
            Self::EvictCache(res) => f
                .debug_struct("EvictCache")
                .field("evicted", &res.evicted.len())
                .field("skipped_in_use", &res.skipped_in_use.len())
                .field("freed_bytes", &res.freed_bytes)
                .finish(),
            Self::UpdateStaged(info) => f.debug_tuple("UpdateStaged").field(info).finish(),
            Self::UpdateApplying(ack) => f.debug_tuple("UpdateApplying").field(ack).finish(),
        }
    }
}

mod base64_bytes {
    use super::B64;
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&B64.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        B64.decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// Top-level Protocol v2 JSON control messages exchanged on WebSocket text frames.
#[expect(
    clippy::large_enum_variant,
    reason = "NodeMessage is deserialized per-frame on the control lane; keeping Hello fields unboxed preserves ergonomic matching across controller and worker crates"
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMessage {
    /// First message sent by the worker node immediately after WebSocket upgrade.
    Hello {
        protocol_version: u32,
        node_id: String,
        node_name: String,
        node_version: String,
        provider: ProviderKind,
        arch: String,
        supported_os: Vec<OsFamily>,
        capabilities: NodeCapabilities,
        capacity: NodeCapacity,
        /// Rust release target triple (e.g. `"x86_64-unknown-linux-gnu"`, `"aarch64-apple-darwin"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_triple: Option<String>,
        /// Ephemeral process-scoped boot identifier distinguishing a real restart from a reconnect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot_id: Option<String>,
        /// Minimum wire protocol version this worker can negotiate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_protocol_version: Option<u32>,
        /// Maximum wire protocol version this worker can negotiate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_protocol_version: Option<u32>,
        /// Pending verification or autonomous rollback report from a recent self-update.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update_report: Option<WorkerUpdateBootReport>,
    },
    /// Server acknowledgement carrying `labd`'s ADR-0003 ownership id and effective limits.
    Welcome {
        protocol_version: u32,
        labd_instance_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_max_vms: Option<u32>,
        memory_reserve_mib: u64,
        artifact_chunk_bytes: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_storage_origin: Option<String>,
        /// Controller semver version string (`env!("CARGO_PKG_VERSION")`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        controller_version: Option<String>,
        /// When `true`, the worker enters update-only recovery mode and admits only update RPCs,
        /// `Doctor`, and `Heartbeat` (skipping hypervisor provider binding).
        #[serde(default)]
        update_only: bool,
    },
    /// Periodic liveness, capacity, and capability refresh sent by the node.
    Heartbeat {
        capacity: NodeCapacity,
        #[serde(default)]
        capabilities: NodeCapabilities,
    },
    /// RPC invocation from `labd` to the worker node.
    RpcRequest {
        id: u64,
        timeout_ms: u64,
        op: NodeRpcOp,
    },
    /// Streaming progress update (`0.0..=1.0`) from the worker node for an in-flight RPC.
    RpcProgress { id: u64, progress: f32 },
    /// Streaming log line from the worker node for an in-flight RPC.
    RpcLog { id: u64, message: String },
    /// Cooperative cancellation signal from `labd` to abort an in-flight RPC task.
    RpcCancel { id: u64 },
    /// Terminal RPC reply from the worker node to `labd`.
    RpcResponse {
        id: u64,
        result: Result<NodeRpcResult, RpcError>,
    },
    /// Request from `labd` to open a multiplexed binary stream.
    StreamOpen {
        stream_id: u32,
        target: StreamTarget,
    },
    /// Node confirmation that the stream target is open and ready for binary frames.
    StreamReady { stream_id: u32 },
    /// Per-stream receive credit replenishment (`bytes` drained by the consumer).
    StreamCredit { stream_id: u32, bytes: u32 },
    /// Half-close marker (e.g. `labd` finished sending all `PushFile` chunks).
    StreamFin { stream_id: u32 },
    /// Terminal stream close sent by either side (with optional byte count or error).
    StreamClose {
        stream_id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes_transferred: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RpcError>,
    },
}

/// Encode a binary stream frame: 4-byte big-endian `stream_id` followed by `payload`.
pub fn encode_stream_frame(stream_id: u32, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(4 + payload.len());
    buf.put_u32(stream_id);
    buf.extend_from_slice(payload);
    buf.freeze()
}

/// Decode a binary stream frame into `(stream_id, payload)` with zero payload copies.
///
/// Returns `None` if the frame is shorter than the 4-byte big-endian stream header.
pub fn decode_stream_frame(frame: &Bytes) -> Option<(u32, Bytes)> {
    if frame.len() < 4 {
        return None;
    }
    let id = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    Some((id, frame.slice(4..)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{MouseButton, MouseInputEvent};

    #[test]
    fn binary_frame_round_trip_is_zero_copy_slice() {
        let frame = encode_stream_frame(42, b"RFB 003.008\n");
        let (id, body) = decode_stream_frame(&frame).unwrap();
        assert_eq!(id, 42);
        assert_eq!(&body[..], b"RFB 003.008\n");
        // Zero-copy invariant: body points directly inside frame's buffer at offset 4.
        assert_eq!(body.as_ptr(), frame[4..].as_ptr());

        let empty = encode_stream_frame(7, &[]);
        let (eid, ebody) = decode_stream_frame(&empty).unwrap();
        assert_eq!(eid, 7);
        assert!(ebody.is_empty());

        assert_eq!(decode_stream_frame(&Bytes::from_static(&[1, 2, 3])), None);
    }

    #[test]
    fn hello_welcome_heartbeat_v2_round_trip() {
        let caps = NodeCapabilities {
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
            cdrom_media: true,
            remote_update: true,
        };
        let cap = NodeCapacity {
            hostname: "kvm-1.internal".into(),
            memory_total_mib: 65_536,
            memory_available_mib: 48_000,
            memory_reserved_mib: 4_096,
            disk_total_gib: 2000,
            disk_free_gib: 1500,
            cpu_threads: 16,
            max_vms: 0,
            running_vms: 3,
            cached_images: vec!["deadbeef".into()],
            ..NodeCapacity::default()
        };
        let hello = NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            node_id: "kvm-1".into(),
            node_name: "KVM Main".into(),
            node_version: "0.2.0".into(),
            provider: ProviderKind::Libvirt,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Windows, OsFamily::Linux],
            capabilities: caps.clone(),
            capacity: cap.clone(),
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            boot_id: Some("boot-123".into()),
            min_protocol_version: Some(MIN_UPDATE_PROTOCOL_VERSION),
            max_protocol_version: Some(PROTOCOL_VERSION),
            update_report: Some(WorkerUpdateBootReport::PendingVerification {
                update_id: Uuid::nil(),
                previous_version: "0.1.9".into(),
            }),
        };
        let json = serde_json::to_string(&hello).unwrap();
        let decoded: NodeMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            NodeMessage::Hello {
                protocol_version: 2,
                provider: ProviderKind::Libvirt,
                target_triple: Some(_),
                boot_id: Some(_),
                update_report: Some(WorkerUpdateBootReport::PendingVerification { .. }),
                ..
            }
        ));

        let welcome = NodeMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            labd_instance_id: "inst-uuid".into(),
            effective_max_vms: None,
            memory_reserve_mib: 4096,
            artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
            artifact_storage_origin: Some("https://acct.r2.cloudflarestorage.com".into()),
            controller_version: Some("0.2.0".into()),
            update_only: false,
        };
        let wjson = serde_json::to_string(&welcome).unwrap();
        assert!(wjson.contains("artifact_storage_origin"));
        let wdec: NodeMessage = serde_json::from_str(&wjson).unwrap();
        assert!(matches!(
            wdec,
            NodeMessage::Welcome {
                protocol_version: 2,
                effective_max_vms: None,
                artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
                artifact_storage_origin: Some(_),
                ..
            }
        ));

        let hb = NodeMessage::Heartbeat {
            capacity: cap,
            capabilities: caps,
        };
        let hb_json = serde_json::to_string(&hb).unwrap();
        assert!(matches!(
            serde_json::from_str::<NodeMessage>(&hb_json).unwrap(),
            NodeMessage::Heartbeat { .. }
        ));
    }

    #[test]
    fn stream_targets_and_credit_round_trip() {
        let console = NodeMessage::StreamOpen {
            stream_id: 1,
            target: StreamTarget::Console {
                backend_ref: "tl-alice-win11-1234".into(),
                protocol: ConsoleProtocol::Rdp,
            },
        };
        let cjson = serde_json::to_string(&console).unwrap();
        assert!(!cjson.contains("\"host\""));
        assert!(!cjson.contains("\"port\""));
        assert!(matches!(
            serde_json::from_str::<NodeMessage>(&cjson).unwrap(),
            NodeMessage::StreamOpen {
                stream_id: 1,
                target: StreamTarget::Console {
                    protocol: ConsoleProtocol::Rdp,
                    ..
                }
            }
        ));

        let credit = NodeMessage::StreamCredit {
            stream_id: 1,
            bytes: 524_288,
        };
        let cr_json = serde_json::to_string(&credit).unwrap();
        assert!(matches!(
            serde_json::from_str::<NodeMessage>(&cr_json).unwrap(),
            NodeMessage::StreamCredit {
                stream_id: 1,
                bytes: 524_288
            }
        ));

        // PullFile requires max_bytes.
        let missing = r#"{"type":"stream_open","stream_id":7,"target":{"kind":"pull_file","backend_ref":"tl-vm","guest_path":"/tmp/a"}}"#;
        assert!(serde_json::from_str::<NodeMessage>(missing).is_err());
    }

    #[test]
    fn rpc_progress_log_cancel_and_v2_ops_round_trip() {
        for msg in [
            NodeMessage::RpcProgress {
                id: 5,
                progress: 0.42,
            },
            NodeMessage::RpcLog {
                id: 5,
                message: "Pulling golden image".into(),
            },
            NodeMessage::RpcCancel { id: 5 },
            NodeMessage::RpcRequest {
                id: 6,
                timeout_ms: 30_000,
                op: NodeRpcOp::SendMouseSequence {
                    backend_ref: "vm1".into(),
                    steps: vec![MouseStep::new(
                        vec![
                            MouseInputEvent::AbsMove { x: 100, y: 200 },
                            MouseInputEvent::Button {
                                button: MouseButton::Left,
                                down: true,
                            },
                        ],
                        None,
                    )],
                },
            },
            NodeMessage::RpcRequest {
                id: 7,
                timeout_ms: 30_000,
                op: NodeRpcOp::ApplyNetwork {
                    backend_ref: "vm1".into(),
                    plan: NetworkPlan::normal(),
                },
            },
            NodeMessage::RpcRequest {
                id: 8,
                timeout_ms: 30_000,
                op: NodeRpcOp::EnsureImage {
                    image: ImageRef::Artifact {
                        image_id: Uuid::nil(),
                        sha256: "abc".into(),
                        size_bytes: 1024,
                        format: "qcow2".into(),
                    },
                },
            },
            NodeMessage::RpcRequest {
                id: 9,
                timeout_ms: 10_000,
                op: NodeRpcOp::EvictImage {
                    sha256: "deadbeef".into(),
                },
            },
        ] {
            let json = serde_json::to_string(&msg).unwrap();
            let _: NodeMessage = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn debug_redacts_secrets_in_exec_and_seed_spec() {
        let seed = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![("user-data".into(), b"password: super-secret-pw".to_vec())],
        };
        let sdbg = format!("{seed:?}");
        assert!(!sdbg.contains("super-secret-pw"));
        assert!(sdbg.contains("user-data"));

        let op = NodeRpcOp::Exec {
            backend_ref: "vm-1".into(),
            program: "cmd.exe".into(),
            args: vec!["/c".into(), "SECRET_TOKEN=topsecret".into()],
            timeout_secs: 30,
        };
        let odbg = format!("{op:?}");
        assert!(!odbg.contains("topsecret"));
        assert!(odbg.contains("<redacted>"));

        let res = NodeRpcResult::Exec(ExecOutput {
            exit_code: 0,
            stdout: "secret-stdout-payload".into(),
            stderr: "secret-stderr-payload".into(),
        });
        let rdbg = format!("{res:?}");
        assert!(!rdbg.contains("secret-stdout-payload"));
        assert!(!rdbg.contains("secret-stderr-payload"));

        // SendKey, SendKeySequence, and ExecuteGuestAct MUST redact keycodes and typed secrets.
        let sk = NodeRpcOp::SendKey {
            backend_ref: "vm-1".into(),
            keycodes: vec![30, 48, 46, 32],
        };
        let sk_dbg = format!("{sk:?}");
        assert!(!sk_dbg.contains("30"));
        assert!(!sk_dbg.contains("48"));
        assert!(sk_dbg.contains("<redacted>"));

        let sks = NodeRpcOp::SendKeySequence {
            backend_ref: "vm-1".into(),
            steps: vec![KeyChordStep {
                keycodes: vec![42, 30, 17],
                action: lab_core::KeyAction::Hold { hold_ms: 120 },
                delay_ms: Some(15),
            }],
            default_delay_ms: 40,
        };
        let sks_dbg = format!("{sks:?}");
        assert!(!sks_dbg.contains("42"));
        assert!(!sks_dbg.contains("120"));
        assert!(sks_dbg.contains("<redacted>"));

        let act = NodeRpcOp::ExecuteGuestAct {
            backend_ref: "vm-1".into(),
            req: GuestActRequest {
                steps: vec![lab_core::GuestActStep::Type {
                    text: "SuperSecretPassword!".into(),
                    delay_ms: None,
                    unicode_mode: None,
                }],
                include_screenshot: true,
                ..Default::default()
            },
        };
        let act_dbg = format!("{act:?}");
        assert!(!act_dbg.contains("SuperSecretPassword!"));
        assert!(act_dbg.contains("<redacted>"));

        let act_res = NodeRpcResult::GuestAct(GuestActResponse {
            steps_executed: 1,
            failed_step: None,
            error: None,
            settle: None,
            screenshot_base64: Some("SECRET_BASE64_PAYLOAD".into()),
            screenshot_meta: None,
        });
        let act_res_dbg = format!("{act_res:?}");
        assert!(!act_res_dbg.contains("SECRET_BASE64_PAYLOAD"));
        assert!(act_res_dbg.contains("has_screenshot: true"));
    }

    #[test]
    fn cua_rpc_ops_results_and_screenshot_stream_target_round_trip() {
        let stream_msg = NodeMessage::StreamOpen {
            stream_id: 9,
            target: StreamTarget::Screenshot {
                backend_ref: "tl-vm-1".into(),
            },
        };
        let sjson = serde_json::to_string(&stream_msg).unwrap();
        assert!(sjson.contains(r#""kind":"screenshot""#));
        assert!(matches!(
            serde_json::from_str::<NodeMessage>(&sjson).unwrap(),
            NodeMessage::StreamOpen {
                stream_id: 9,
                target: StreamTarget::Screenshot { .. }
            }
        ));

        for op in [
            NodeRpcOp::SendKeySequence {
                backend_ref: "vm-1".into(),
                steps: vec![KeyChordStep::press(vec![28])],
                default_delay_ms: 25,
            },
            NodeRpcOp::SendMouseSequence {
                backend_ref: "vm-1".into(),
                steps: vec![MouseStep::new(
                    vec![MouseInputEvent::AbsMove { x: 100, y: 200 }],
                    Some(30),
                )],
            },
            NodeRpcOp::DisplayGeometry {
                backend_ref: "vm-1".into(),
            },
            NodeRpcOp::ReleaseAllInputs {
                backend_ref: "vm-1".into(),
            },
            NodeRpcOp::ExecuteGuestAct {
                backend_ref: "vm-1".into(),
                req: GuestActRequest {
                    steps: vec![lab_core::GuestActStep::Sleep { ms: 25 }],
                    ..Default::default()
                },
            },
            NodeRpcOp::ListMedia {
                backend_ref: "vm-1".into(),
            },
            NodeRpcOp::AttachMedia {
                backend_ref: "vm-1".into(),
                media: ImageRef::Artifact {
                    image_id: Uuid::nil(),
                    sha256: "a".repeat(64),
                    size_bytes: 4096,
                    format: "iso".into(),
                },
                target_dev: Some("sda".into()),
            },
            NodeRpcOp::EjectMedia {
                backend_ref: "vm-1".into(),
                target_dev: None,
            },
        ] {
            assert_eq!(op.backend_ref(), Some("vm-1"));
            let msg = NodeMessage::RpcRequest {
                id: 99,
                timeout_ms: 10_000,
                op,
            };
            let json = serde_json::to_string(&msg).unwrap();
            let _: NodeMessage = serde_json::from_str(&json).unwrap();
        }

        for result in [
            NodeRpcResult::DisplayGeometry(DisplayGeometry::from_physical_with_scale(
                2880, 1800, 2.0,
            )),
            NodeRpcResult::GuestAct(GuestActResponse {
                steps_executed: 2,
                failed_step: None,
                error: None,
                settle: None,
                screenshot_base64: None,
                screenshot_meta: None,
            }),
            NodeRpcResult::MediaSlots(vec![CdromSlot {
                target_dev: "sda".into(),
                source_path: Some("/cache/sha256/abc.iso".into()),
                boot_order: Some(1),
            }]),
            NodeRpcResult::MediaSlot(CdromSlot {
                target_dev: "sda".into(),
                source_path: None,
                boot_order: Some(1),
            }),
        ] {
            let msg = NodeMessage::RpcResponse {
                id: 99,
                result: Ok(result),
            };
            let json = serde_json::to_string(&msg).unwrap();
            let _: NodeMessage = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn rpc_error_maps_losslessly_to_lab_error() {
        let cases = [
            (RpcError::not_found("vm-1"), "not_found"),
            (RpcError::invalid("bad", Some("fix")), "invalid"),
            (
                RpcError::forbidden("not ours", Some("check instance")),
                "forbidden",
            ),
            (RpcError::capacity("full", None), "capacity"),
            (RpcError::conflict("busy", None), "conflict"),
            (RpcError::unsupported("snap", None), "unsupported"),
            (RpcError::backend("boom", None), "backend"),
            (RpcError::timeout("slow", None), "backend"),
            (RpcError::cancelled("aborted"), "backend"),
        ];
        for (err, expected_code) in cases {
            let lab: LabError = err.into();
            assert_eq!(lab.code(), expected_code);
        }

        // Verify LabError::Forbidden survives a full wire round-trip without collapsing to Backend.
        let orig = LabError::forbidden("ADR-0003 ownership mismatch", Some("Use owning instance"));
        let wire: RpcError = RpcError::from(&orig);
        assert_eq!(wire.code, RpcErrorCode::Forbidden);
        let json = serde_json::to_string(&wire).unwrap();
        let decoded: RpcError = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.code, RpcErrorCode::Forbidden);
        let round_tripped = decoded.into_lab_error();
        assert_eq!(round_tripped.code(), "forbidden");
    }

    #[test]
    fn legacy_v2_hello_and_welcome_deserialize_with_default_update_fields() {
        let legacy_hello = r#"{
            "type": "hello",
            "protocol_version": 2,
            "node_id": "kvm-legacy",
            "node_name": "Legacy KVM",
            "node_version": "0.1.0",
            "provider": "libvirt",
            "arch": "x86_64",
            "supported_os": ["linux"],
            "capabilities": {"live_snapshots": true},
            "capacity": {
                "hostname": "legacy.internal",
                "memory_total_mib": 16384,
                "memory_available_mib": 8192,
                "memory_reserved_mib": 2048,
                "disk_total_gib": 500,
                "disk_free_gib": 250,
                "cpu_threads": 8,
                "max_vms": 0,
                "running_vms": 0
            }
        }"#;
        match serde_json::from_str::<NodeMessage>(legacy_hello).unwrap() {
            NodeMessage::Hello {
                protocol_version,
                capabilities,
                target_triple,
                boot_id,
                min_protocol_version,
                max_protocol_version,
                update_report,
                ..
            } => {
                assert_eq!(protocol_version, 2);
                assert!(capabilities.live_snapshots);
                assert!(!capabilities.remote_update);
                assert!(target_triple.is_none());
                assert!(boot_id.is_none());
                assert!(min_protocol_version.is_none());
                assert!(max_protocol_version.is_none());
                assert!(update_report.is_none());
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        let legacy_welcome = r#"{
            "type": "welcome",
            "protocol_version": 2,
            "labd_instance_id": "inst-legacy",
            "memory_reserve_mib": 2048,
            "artifact_chunk_bytes": 67108864
        }"#;
        match serde_json::from_str::<NodeMessage>(legacy_welcome).unwrap() {
            NodeMessage::Welcome {
                protocol_version,
                controller_version,
                update_only,
                ..
            } => {
                assert_eq!(protocol_version, 2);
                assert!(controller_version.is_none());
                assert!(!update_only);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }
    }

    #[test]
    fn update_rpc_ops_results_and_update_only_gating_round_trip() {
        let uid = Uuid::nil();
        let ops = [
            NodeRpcOp::StageUpdate {
                update_id: uid,
                target_version: "0.4.0".into(),
                retry_failed: true,
            },
            NodeRpcOp::ApplyUpdate {
                update_id: uid,
                target_version: "0.4.0".into(),
                expected_sha256: "a".repeat(64),
                restart_delay_ms: 500,
            },
            NodeRpcOp::ConfirmUpdate { update_id: uid },
            NodeRpcOp::RollbackUpdate {
                update_id: uid,
                reason: "doctor check failed".into(),
            },
        ];

        for op in ops {
            assert!(op.allowed_in_update_only());
            assert_eq!(op.backend_ref(), None);
            let msg = NodeMessage::RpcRequest {
                id: 77,
                timeout_ms: 60_000,
                op,
            };
            let json = serde_json::to_string(&msg).unwrap();
            assert!(!json.contains("allow_downgrade"));
            let _: NodeMessage = serde_json::from_str(&json).unwrap();
        }
        assert!(NodeRpcOp::Doctor.allowed_in_update_only());
        assert!(!NodeRpcOp::List.allowed_in_update_only());
        assert!(
            !NodeRpcOp::Start {
                backend_ref: "vm-1".into()
            }
            .allowed_in_update_only()
        );

        for res in [
            NodeRpcResult::UpdateStaged(StagedUpdateInfo {
                target_version: "0.4.0".into(),
                target_triple: "x86_64-unknown-linux-gnu".into(),
                sha256: "b".repeat(64),
                already_installed: false,
            }),
            NodeRpcResult::UpdateApplying(ApplyUpdateAck { will_restart: true }),
        ] {
            let msg = NodeMessage::RpcResponse {
                id: 77,
                result: Ok(res),
            };
            let json = serde_json::to_string(&msg).unwrap();
            let _: NodeMessage = serde_json::from_str(&json).unwrap();
        }
    }
}
