//! Unified Testlab worker node binary crate (`lab-node`).
//!
//! Strictly decoupled from `labctl` and `object_store`: links `lab-libvirt` only on Linux and
//! `lab-tart` only on macOS, sharing the Protocol v2 transport in [`lab_node`] and pure doctor
//! contracts in [`lab_core::doctor`].

pub mod artifacts;
pub mod cli;
pub mod config;
pub mod doctor;
pub mod http;
pub mod join;
pub mod leave;
pub mod run;
pub mod service;
pub mod status;
pub mod upgrade;
