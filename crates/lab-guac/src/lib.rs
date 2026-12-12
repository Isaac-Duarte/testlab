//! Guacamole protocol client for the guacd side of Testlab's browser consoles.
//!
//! The browser runs guacamole-common-js; labd upgrades its request to a WebSocket and uses
//! this crate to:
//!
//! 1. turn a lab-core [`ConsoleEndpoint`](lab_core::ConsoleEndpoint) into a guacd protocol
//!    and parameters ([`connection_config`]),
//! 2. connect to guacd and run the handshake ([`connect`]),
//! 3. relay instructions between the WebSocket and guacd ([`relay()`]).
//!
//! guacd (the official `guacamole/guacd` image) does the actual VNC/RDP/SSH work. Its 1.6.0
//! build has no SPICE plugin, so SPICE endpoints are rejected up front with a hint.

pub mod error;
pub mod handshake;
pub mod headless;
pub mod params;
pub mod protocol;
pub mod recording;
pub mod relay;
pub mod status;

pub use error::{GuacError, GuacResult};
pub use handshake::{
    ClientInfo, ConnectionConfig, GuacdSession, ProtocolVersion, connect, handshake,
};
pub use headless::{
    HeadlessEndReason, HeadlessRecordingConfig, HeadlessRecordingStats, record_headless,
    record_headless_session,
};
pub use params::{
    SPICE_HINT, connection_config, connection_config_with_options, join_config, supported,
};
pub use protocol::{Instruction, LengthUnit, ParseError, Parser};
pub use recording::{
    DEFAULT_MAX_RECORDING_BYTES, GuacRecorder, RecordingControl, RecordingOutcome,
    RecordingPauseGuard, RecordingTarget, should_record_instruction,
};
pub use relay::{
    ClientFrame, EndReason, RelayConfig, RelayStats, SUBPROTOCOL, ServerFrame, reject, relay,
    relay_with_pause,
};
pub use status::Status;
