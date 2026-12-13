//! labctl: the Testlab command-line tool.
//!
//! - [`client`]: a thin client for labd's JSON API.
//! - [`render`]: human-friendly tables for API objects.
//! - [`mcp`]: stdio Model Context Protocol (MCP) server for AI-driven VM and software testing.
//! - [`cli`]: argument parsing and command dispatch (main.rs is a thin wrapper).

pub mod cli;
pub mod client;
pub mod mcp;
pub mod render;
