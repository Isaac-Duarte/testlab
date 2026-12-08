//! labctl: the Testlab command-line tool.
//!
//! - [`doctor`]: host readiness checks (pure parsers + evaluators, separate from the IO).
//! - [`client`]: a thin client for labd's JSON API.
//! - [`render`]: human-friendly tables for API objects.
//! - [`cli`]: argument parsing and command dispatch (main.rs is a thin wrapper).

pub mod cli;
pub mod client;
pub mod doctor;
pub mod render;
