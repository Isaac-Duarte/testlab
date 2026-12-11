//! labctl: the Testlab command-line tool.
//!
//! - [`doctor`]: host readiness checks (pure parsers + evaluators, separate from the IO).
//! - [`client`]: a thin client for labd's JSON API.
//! - [`render`]: human-friendly tables for API objects.
//! - [`upload`]: resumable 64 MiB ISO and software pack artifact uploader.
//! - [`mcp`]: stdio Model Context Protocol (MCP) server for AI-driven VM and software testing.
//! - [`cli`]: argument parsing and command dispatch (main.rs is a thin wrapper).

pub mod cli;
pub mod client;
pub mod doctor;
pub mod mcp;
pub mod render;
pub mod upload;
