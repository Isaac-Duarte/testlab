//! Testlab core: the domain model shared by every crate, and the [`Provider`] trait
//! that each machine backend (libvirt, containers, Tart/macOS) implements.
//!
//! Types deriving `TS` are exported to `web/src/lib/api/types/` by `cargo test -p lab-core`
//! (ts-rs writes bindings during tests), so the SvelteKit UI shares these exact shapes.

pub mod error;
pub mod model;
pub mod provider;

pub use error::{LabError, LabResult};
pub use model::*;
pub use provider::{ConsoleEndpoint, CreateSpec, DiscoveredMachine, ExecOutput, Provider};
