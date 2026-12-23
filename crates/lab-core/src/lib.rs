//! Core Testlab domain contracts shared across every workspace crate.
//!
//! This crate is a leaf dependency with no HTTP, database, or hypervisor runtime crates. It
//! defines:
//! - Domain models ([`model`]), HTTP API payloads ([`api`]), image catalog schemas ([`images`]),
//!   generic software pack & runbook schemas ([`packs`]), guest-agent constants ([`agent`]),
//!   distributed node & upload contracts ([`node`]), network condition validation ([`network`]),
//!   and storage records ([`storage`]).
//! - The [`Provider`] trait implemented by machine backends (libvirt, containers, Tart).
//! - Actionable typed errors ([`LabError`], [`LabResult`]).
//! - Pure `&str` Linux `/proc` parsers ([`procfs`]) shared by `labd` and `labctl`.
//!
//! Every API type derives `ts_rs::TS` and `utoipa::ToSchema` via the crate-internal `api_type!`
//! macro. Running `cargo test -p lab-core` exports TypeScript bindings into
//! `web/src/lib/api/types/` so the SvelteKit UI stays in lockstep with the Rust API contract.

/// Derives serialization, OpenAPI schema, and `ts-rs` TypeScript export for public API types.
macro_rules! api_type {
    ($($item:item)*) => {$(
        #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, ts_rs::TS, utoipa::ToSchema, PartialEq)]
        #[ts(export, export_to = "../../../web/src/lib/api/types/")]
        $item
    )*};
}

/// Same as `api_type!`, omitting `#[derive(Debug)]` so secret-bearing DTOs provide a manual
/// redacting [`std::fmt::Debug`] implementation.
macro_rules! api_type_no_debug {
    ($($item:item)*) => {$(
        #[derive(Clone, serde::Serialize, serde::Deserialize, ts_rs::TS, utoipa::ToSchema, PartialEq)]
        #[ts(export, export_to = "../../../web/src/lib/api/types/")]
        $item
    )*};
}

/// Shared serde default helper returning `true`.
pub(crate) const fn default_true() -> bool {
    true
}

pub mod agent;
pub mod api;
pub mod auth;
pub mod battery;
pub mod cua;
pub mod doctor;
pub mod error;
pub mod images;
pub mod keymap;
pub mod labels;
pub mod model;
pub mod mouse;
pub mod network;
pub mod node;
pub mod packs;
pub mod png;
pub mod procfs;
pub mod provider;
pub mod stats;
pub mod storage;
pub mod thermal;
pub mod wifi;
pub mod xml;

pub use agent::*;
pub use api::*;
pub use auth::*;
pub use battery::{
    BatteryConfig, BatteryLimits, BatteryOptions, BatteryPreset, BatteryState,
    BatteryStateResponse, PatchBatteryRequest, SetBatteryRequest, battery_presets,
    find_battery_preset,
};
pub use cua::*;
pub use error::{LabError, LabResult};
pub use images::*;
pub use labels::*;
pub use model::*;
pub use mouse::{MouseButton, MouseInputEvent};
pub use network::{
    NetAvailability, NetLimits, NetPreset, NetShaping, NetworkCondition, NetworkMode,
    NetworkOptions, NodeNetworkOptions,
};
pub use node::*;
pub use packs::*;
#[cfg(feature = "png")]
pub use png::{downscale_rgb8_area, encode_rgb8_png, scaled_dimensions};
pub use provider::{
    ArchiveProvider, BatteryProvider, CdromSlot, CloneSpec, ConsoleEndpoint, ConsoleScope,
    CreateSpec, CuaProvider, DiscoveredMachine, DomainSample, ExecOutput, GuestProvider,
    MachineExport, MachineOpsProvider, MediaProvider, NetworkPlan, NetworkProvider, NicInfo,
    Ownership, ProgressFn, Provider, SnapshotProvider, ThermalProvider, WifiProvider,
};
pub use storage::*;
pub use thermal::{
    PatchThermalRequest, SetThermalRequest, ThermalConfig, ThermalLimits, ThermalOptions,
    ThermalPreset, ThermalSensor, ThermalSensorPatch, ThermalStateResponse,
};
pub use wifi::{
    AttachWifiRequest, HostWifiAdapter, MachineWifiAttachment, MachineWifiResponse,
    WifiAdapterStatus, WifiOptions,
};
