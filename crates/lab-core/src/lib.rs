//! Testlab core: the domain model shared by every crate, and the [`Provider`] trait
//! that each machine backend (libvirt, containers, Tart/macOS) implements.
//!
//! Types deriving `TS` are exported to `web/src/lib/api/types/` by `cargo test -p lab-core`
//! (ts-rs writes bindings during tests), so the SvelteKit UI shares these exact shapes.

/// Derives for every type the API exposes, and ts-rs export to the web UI.
macro_rules! api_type {
    ($($item:item)*) => {$(
        #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, ts_rs::TS, utoipa::ToSchema, PartialEq)]
        #[ts(export, export_to = "../../../web/src/lib/api/types/")]
        $item
    )*};
}

pub mod agent;
pub mod api;
pub mod error;
pub mod images;
pub mod model;
pub mod network;
pub mod provider;
pub mod storage;

pub use agent::*;
pub use api::*;
pub use error::{LabError, LabResult};
pub use images::*;
pub use model::*;
pub use network::{
    NetAvailability, NetLimits, NetPreset, NetShaping, NetworkCondition, NetworkMode,
    NetworkOptions,
};
pub use provider::{
    ConsoleEndpoint, ConsoleScope, CreateSpec, DiscoveredMachine, ExecOutput, MachineExport,
    NetworkPlan, NicInfo, Ownership, ProgressFn, Provider,
};
pub use storage::*;
