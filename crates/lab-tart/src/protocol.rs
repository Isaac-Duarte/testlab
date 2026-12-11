//! Versioned WebSocket wire protocol shared between `labd`'s [`crate::NodeHub`] and the
//! remote `lab-tart-node` daemon.
//!
//! Control frames (handshake, heartbeats, RPC requests/responses, stream lifecycle) travel as
//! JSON text frames ([`NodeMessage`]). High-throughput byte streams (VNC RFB TCP tunnels and
//! guest file push/pull transfers) travel as binary frames prefixed with a 4-byte big-endian
//! `stream_id` ([`encode_stream_frame`] / [`decode_stream_frame`]), keeping frame sizes at or
//! below [`MAX_STREAM_CHUNK_BYTES`] (64 KiB) with zero base64 inflation.

use std::fmt;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    CloneSpec, CreateSpec, DiscoveredMachine, ExecOutput, LabError, MachineState, NodeCapacity,
    Resources, Snapshot,
};
use serde::{Deserialize, Serialize};

/// Current wire protocol version exchanged in `Hello` / `Welcome`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum raw payload size per binary WebSocket stream frame (64 KiB).
pub const MAX_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Default maximum bytes streamed for a [`StreamTarget::PullFile`] when `max_bytes` is omitted (64 MiB).
pub const DEFAULT_MAX_PULL_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Interval between node heartbeats and WebSocket pings (well below Cloudflare's 100s timeout).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum idle time without any inbound frame before `labd` marks the node offline.
pub const LIVENESS_TIMEOUT: Duration = Duration::from_secs(75);

/// How long an ephemeral loopback VNC bridge listener waits for `guacd` to connect
/// (60s console ticket TTL + 15s `guacd` handshake margin).
pub const VNC_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(75);

/// Hard limit imposed by Apple's Virtualization.framework (SLA 2.B.iii) on concurrent macOS VMs.
pub const MAX_MACOS_CONCURRENT_VMS: u32 = 2;

/// Transport-agnostic WebSocket frame enum so [`crate::NodeHub`] stays decoupled from `axum`
/// and `tokio-tungstenite`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    /// UTF-8 JSON control message ([`NodeMessage`]).
    Text(String),
    /// Multiplexed binary stream frame (`[stream_id: u32 BE][payload]`).
    Binary(Vec<u8>),
    /// WebSocket ping control frame.
    Ping(Vec<u8>),
    /// WebSocket pong control frame.
    Pong(Vec<u8>),
    /// WebSocket close frame with optional reason text.
    Close(Option<String>),
}

/// Machine-readable error category sent across the node wire protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    NotFound,
    Invalid,
    Capacity,
    Conflict,
    Unsupported,
    Backend,
    Timeout,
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

    /// Convert this wire error back into a domain [`LabError`].
    pub fn into_lab_error(self) -> LabError {
        match self.code {
            RpcErrorCode::NotFound => LabError::NotFound { what: self.message },
            RpcErrorCode::Invalid => LabError::Invalid {
                message: self.message,
                hint: self.hint,
                field: None,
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
            RpcErrorCode::Backend | RpcErrorCode::Timeout => LabError::Backend {
                message: self.message,
                hint: self.hint,
            },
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
                Self::backend(message.clone(), hint.as_deref())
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

/// VNC console availability and ephemeral passphrase returned by the remote node for a VM.
///
/// The [`fmt::Debug`] implementation redacts `password` so VNC passphrases are never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleInfo {
    /// Whether the VM currently has an active local VNC listener on the Mac node.
    pub available: bool,
    /// Ephemeral VNC passphrase printed by `tart run`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl fmt::Debug for ConsoleInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleInfo")
            .field("available", &self.available)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Target of a multiplexed binary WebSocket stream opened by `labd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamTarget {
    /// Raw bidirectional RFB VNC TCP stream to a running Tart VM's local VNC server.
    Vnc { backend_ref: String },
    /// Host-to-guest file transfer (`labd` streams binary chunks, then `StreamFin`).
    PushFile {
        backend_ref: String,
        guest_path: String,
        size_bytes: u64,
    },
    /// Guest-to-host file transfer (node streams binary chunks up to `max_bytes`, then `StreamClose`).
    PullFile {
        backend_ref: String,
        guest_path: String,
        max_bytes: u64,
    },
}

/// Remote procedure calls dispatched from `labd` to the Mac node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NodeRpcOp {
    List,
    State {
        backend_ref: String,
    },
    Create {
        spec: CreateSpec,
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
    DiscardSavedState {
        backend_ref: String,
    },
    Reboot {
        backend_ref: String,
    },
    Delete {
        backend_ref: String,
    },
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
    ConsoleInfo {
        backend_ref: String,
    },
    IpAddress {
        backend_ref: String,
    },
    GuestPing {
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
    Resize {
        backend_ref: String,
        resources: Resources,
    },
}

/// Successful payload returned by a [`NodeRpcOp`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum NodeRpcResult {
    Unit,
    String(String),
    OptString(Option<String>),
    Bool(bool),
    /// Binary payload (e.g. PNG screenshot), base64-encoded inside JSON.
    Bytes(#[serde(with = "base64_bytes")] Vec<u8>),
    MachineState(MachineState),
    Machines(Vec<DiscoveredMachine>),
    Snapshots(Vec<Snapshot>),
    Console(ConsoleInfo),
    Exec(ExecOutput),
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

/// Top-level JSON control messages exchanged on WebSocket text frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMessage {
    /// First message sent by the remote node immediately after WebSocket upgrade.
    Hello {
        protocol_version: u32,
        node_id: String,
        node_name: String,
        version: String,
        capacity: NodeCapacity,
    },
    /// Server acknowledgement carrying `labd`'s instance id and effective concurrency cap.
    Welcome {
        protocol_version: u32,
        labd_instance_id: String,
        max_vms: u32,
    },
    /// Periodic liveness and capacity update sent by the node every [`HEARTBEAT_INTERVAL`].
    Heartbeat { capacity: NodeCapacity },
    /// RPC invocation from `labd` to the node.
    RpcRequest {
        id: u64,
        timeout_ms: u64,
        op: NodeRpcOp,
    },
    /// RPC reply from the node to `labd`.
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
pub fn encode_stream_frame(stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&stream_id.to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Decode a binary stream frame into `(stream_id, payload)`. Returns `None` if fewer than 4 bytes.
pub fn decode_stream_frame(frame: &[u8]) -> Option<(u32, &[u8])> {
    if frame.len() < 4 {
        return None;
    }
    let id = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    Some((id, &frame[4..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_frame_round_trip() {
        let frame = encode_stream_frame(42, b"RFB 003.008\n");
        let (id, body) = decode_stream_frame(&frame).unwrap();
        assert_eq!(id, 42);
        assert_eq!(body, b"RFB 003.008\n");

        let empty = encode_stream_frame(7, &[]);
        assert_eq!(decode_stream_frame(&empty), Some((7, &[][..])));
        assert_eq!(decode_stream_frame(&[1, 2, 3]), None);
    }

    #[test]
    fn rpc_error_maps_losslessly_to_lab_error() {
        let cases = [
            (
                RpcError::not_found("mac-1"),
                "not_found",
                "mac-1 was not found",
            ),
            (
                RpcError::capacity("at limit", Some("Stop a VM")),
                "capacity",
                "not enough capacity: at limit",
            ),
            (
                RpcError::unsupported("Live snapshots", Some("Stop first")),
                "unsupported",
                "Live snapshots is not supported for this machine type",
            ),
            (RpcError::conflict("busy", None), "conflict", "busy"),
            (RpcError::invalid("bad arg", None), "invalid", "bad arg"),
            (
                RpcError::timeout("timed out", Some("Retry")),
                "backend",
                "backend error: timed out",
            ),
        ];
        for (wire, expected_code, expected_msg) in cases {
            let lab: LabError = wire.clone().into();
            assert_eq!(lab.code(), expected_code);
            assert_eq!(lab.to_string(), expected_msg);
            assert_eq!(lab.hint(), wire.hint.as_deref());
        }
    }

    #[test]
    fn console_info_debug_redacts_password() {
        let info = ConsoleInfo {
            available: true,
            password: Some("super-secret-pass-phrase".into()),
        };
        let dbg = format!("{info:?}");
        assert!(!dbg.contains("super-secret-pass-phrase"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn bytes_result_serializes_base64() {
        let msg = NodeMessage::RpcResponse {
            id: 9,
            result: Ok(NodeRpcResult::Bytes(vec![0x89, b'P', b'N', b'G'])),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("iVBORw=="));
        let back: NodeMessage = serde_json::from_str(&json).unwrap();
        match back {
            NodeMessage::RpcResponse {
                id: 9,
                result: Ok(NodeRpcResult::Bytes(b)),
            } => assert_eq!(b, vec![0x89, b'P', b'N', b'G']),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn clone_and_hibernate_ops_round_trip() {
        let ops = [
            NodeRpcOp::Clone {
                spec: CloneSpec {
                    source_backend_ref: "tl-alice-src-1111".into(),
                    target_backend_name: "tl-alice-dst-2222".into(),
                    snapshot: Some("clean".into()),
                    resources: Some(Resources {
                        vcpus: 6,
                        memory_mib: 12_288,
                        disk_gib: 64,
                    }),
                    network: None,
                },
            },
            NodeRpcOp::Hibernate {
                backend_ref: "tl-alice-src-1111".into(),
            },
            NodeRpcOp::DiscardSavedState {
                backend_ref: "tl-alice-src-1111".into(),
            },
        ];
        for (idx, op) in ops.into_iter().enumerate() {
            let msg = NodeMessage::RpcRequest {
                id: idx as u64 + 1,
                timeout_ms: 30_000,
                op,
            };
            let json = serde_json::to_string(&msg).unwrap();
            let decoded: NodeMessage = serde_json::from_str(&json).unwrap();
            assert!(matches!(decoded, NodeMessage::RpcRequest { .. }));
        }
    }

    #[test]
    fn pull_file_requires_max_bytes() {
        let json = serde_json::to_string(&NodeMessage::StreamOpen {
            stream_id: 7,
            target: StreamTarget::PullFile {
                backend_ref: "tl-vm".into(),
                guest_path: "/tmp/a".into(),
                max_bytes: DEFAULT_MAX_PULL_FILE_BYTES,
            },
        })
        .unwrap();
        let decoded: NodeMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            NodeMessage::StreamOpen {
                stream_id: 7,
                target: StreamTarget::PullFile {
                    max_bytes: DEFAULT_MAX_PULL_FILE_BYTES,
                    ..
                }
            }
        ));

        let missing = r#"{"type":"stream_open","stream_id":7,"target":{"kind":"pull_file","backend_ref":"tl-vm","guest_path":"/tmp/a"}}"#;
        assert!(serde_json::from_str::<NodeMessage>(missing).is_err());
    }
}
