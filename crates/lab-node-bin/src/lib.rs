//! Unified Testlab worker node binary crate (`lab-node`).
//!
//! Strictly decoupled from `labctl` and `object_store`: links `lab-libvirt` only on Linux and
//! `lab-tart` only on macOS, sharing the Protocol v2 worker runtime in [`lab_node_worker`],
//! wire/trait contracts in [`lab_node_proto`], and pure doctor contracts in [`lab_core::doctor`].

pub mod applier;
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
