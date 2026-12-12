//! Generic Software Packs, Runbook Scripts, structured health checks, and hybrid log collection
//! contracts (ADR-0008).
//!
//! This module defines the vendor-neutral domain models, TOML v1 manifest schemas
//! ([`PackManifest`] and [`RunbookManifest`]), strict validation helpers, and HTTP API DTOs
//! shared across `labd`, `labctl`, `lab-mcp`, and the web UI.

mod dto;
mod manifest;
mod validation;

#[cfg(test)]
mod tests;

pub use dto::*;
pub use manifest::*;
pub use validation::*;

/// Supported `schema_version` for `.pack.toml` and `.runbook.toml` manifests.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Maximum length in bytes of a pack, action, or runbook slug (`^[a-z0-9][a-z0-9-]{0,47}$`).
pub const MAX_SLUG_LEN: usize = 48;

/// Maximum length in bytes of a parameter or install-option key (`^[a-z][a-z0-9_]{0,47}$`).
pub const MAX_PARAM_KEY_LEN: usize = 48;

/// Maximum number of Markdown steps in a guided checklist.
pub const MAX_GUIDED_STEPS: usize = 50;

/// Maximum character count of a single guided checklist step.
pub const MAX_GUIDED_STEP_CHARS: usize = 4_000;

/// Maximum number of individual check items allowed in [`StructuredHealthResult::checks`].
pub const MAX_HEALTH_CHECKS: usize = 32;

/// Maximum serialized JSON payload size for [`StructuredHealthResult`] (64 KiB).
pub const MAX_HEALTH_JSON_BYTES: usize = 64 * 1024;

/// Maximum allowed artifact size configured in a pack manifest (2 GiB).
pub const MAX_PACK_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default maximum artifact size when omitted from [`PackArtifactSpec`] (512 MiB).
pub const DEFAULT_PACK_ARTIFACT_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Default download cache TTL in hours for [`PackArtifactSpec`].
pub const DEFAULT_CACHE_TTL_HOURS: u32 = 24;

/// Default maximum events per source for [`WindowsEventLogSpec`].
pub const DEFAULT_WINDOWS_EVENT_LOG_MAX_EVENTS: u32 = 2_500;

/// Default maximum lines per unit for [`JournaldLogSpec`].
pub const DEFAULT_JOURNALD_MAX_LINES: u32 = 50_000;

/// Default maximum captured bytes for [`MacOsUnifiedLogSpec`] (20 MiB).
pub const DEFAULT_MACOS_UNIFIED_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Maximum allowed length of a manifest regex pattern string.
pub const MAX_REGEX_PATTERN_LEN: usize = 1_024;
