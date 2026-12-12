//! Computer-Use Agent (CUA) domain contracts shared across `lab-core`, `lab-node`,
//! hypervisor providers, `labd`, `lab-mcp`, and `labctl`.
//!
//! Organized into focused submodules so `api.rs` stays concise:
//! - [`input`]: batched key/mouse sequencing, split key actions, Unicode modes, display geometry.
//! - [`screenshot`]: lossless image formats, crop regions, query parameters, coordinate metadata.
//! - [`ui_tree`]: hierarchical/YAML accessibility tree snapshots, epoch refs, window focus.
//! - [`act`]: sequential macro actions (`guest_act`) and visual-settle options/reports.
//! - [`wait`]: guest condition-waiting primitives (`guest_wait_for`).
//! - [`trajectory`]: intent-annotated JSONL trajectory events paired with `.guac` recordings.
//! - [`hitl`]: human-in-the-loop takeover/approval gates and vault-backed secret typing.
//! - [`profile`]: selectable MCP tool catalog profiles (`full`, `cua`, `infra`).

pub mod act;
pub mod act_exec;
pub mod hitl;
pub mod input;
pub mod profile;
pub mod screenshot;
pub mod trajectory;
pub mod ui_tree;
pub mod wait;

pub use act::{
    DEFAULT_SETTLE_GRACE_MS, DEFAULT_SETTLE_POLL_MS, DEFAULT_SETTLE_STABLE_MS,
    DEFAULT_SETTLE_THRESHOLD, DEFAULT_SETTLE_TIMEOUT_MS, GuestActRequest, GuestActResponse,
    GuestActStep, SettleOptions, SettleReport,
};
pub use act_exec::execute_guest_act_default;
pub use hitl::{
    GuestTypeSecretRequest, HitlApproval, HitlMachineState, HitlRequest, HitlResumeRequest,
    HitlStatus,
};
pub use input::{DisplayGeometry, KeyAction, KeyChordStep, MouseStep, UnicodeMode};
pub use profile::McpProfile;
pub use screenshot::{CropRegion, ScreenshotFormat, ScreenshotMeta, ScreenshotQuery};
pub use trajectory::{
    StartHeadlessRecordingRequest, StartHeadlessRecordingResponse, StopHeadlessRecordingResponse,
    TrajectoryEvent,
};
pub use ui_tree::{
    FocusWindowRequest, UiElement, UiTreeFormat, UiTreeRequest, UiTreeResponse, UiWindow,
};
pub use wait::{GuestWaitCondition, GuestWaitForRequest, GuestWaitForResponse};
