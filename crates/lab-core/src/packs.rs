//! Generic Software Packs, Runbook Scripts, structured health checks, and hybrid log collection
//! contracts (ADR-0008).
//!
//! This module defines the vendor-neutral domain models, TOML v1 manifest schemas
//! ([`PackManifest`] and [`RunbookManifest`]), strict validation helpers, and HTTP API DTOs
//! shared across `labd`, `labctl`, `lab-mcp`, and the web UI.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use regex::RegexBuilder;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{LabError, LabResult, OsFamily};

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

/// Compiled DFA/NFA size limit applied when validating manifest regexes (256 KiB).
const MAX_REGEX_COMPILED_SIZE: usize = 256 * 1024;

/// Maximum hook timeout in seconds (2 hours).
const MAX_HOOK_TIMEOUT_SECS: u32 = 7_200;

/// Maximum post-install health settling window in seconds (30 minutes).
const MAX_POST_CHECK_WAIT_SECS: u32 = 1_800;

fn default_true() -> bool {
    true
}

fn default_pack_version() -> String {
    "1.0.0".to_owned()
}

fn default_category() -> String {
    "general".to_owned()
}

const fn default_cache_ttl_hours() -> u32 {
    DEFAULT_CACHE_TTL_HOURS
}

const fn default_pack_artifact_max_bytes() -> u64 {
    DEFAULT_PACK_ARTIFACT_MAX_BYTES
}

const fn default_windows_event_log_max_events() -> u32 {
    DEFAULT_WINDOWS_EVENT_LOG_MAX_EVENTS
}

const fn default_journald_max_lines() -> u32 {
    DEFAULT_JOURNALD_MAX_LINES
}

fn default_macos_unified_log_last() -> String {
    "24h".to_owned()
}

const fn default_macos_unified_log_max_bytes() -> u64 {
    DEFAULT_MACOS_UNIFIED_LOG_MAX_BYTES
}

api_type! {
    /// How a software pack or runbook script entered Testlab.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum PackSource {
        /// Authored or edited in the Admin Web UI or REST API.
        #[default]
        Ui,
        /// Imported from a portable TOML manifest via UI, REST, or CLI.
        Imported,
        /// Synced from the server's configured `packs_dir` (read-only in the UI).
        Gitops,
    }

    /// Data type of a pack parameter, action parameter, runbook parameter, or install option.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ParamKind {
        #[default]
        String,
        Secret,
        Bool,
        Int,
        Enum,
    }

    /// How a software pack is installed on a given [`OsFamily`].
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum PackMode {
        /// Executed unattended inside the guest via the guest script runner.
        Automatic,
        /// User follows an ordered Markdown checklist and ticks steps off.
        Guided,
        /// Disabled / unavailable for this OS family.
        #[default]
        Off,
    }

    /// Script interpreter used to execute a pack hook, action, or runbook script.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum PackShell {
        /// Windows PowerShell (`powershell.exe`).
        Powershell,
        /// POSIX `/bin/sh`.
        Sh,
        /// GNU Bash (`/bin/bash`).
        Bash,
        /// Cross-platform PowerShell Core (`pwsh`).
        Pwsh,
    }

    /// Where an automatic OS install obtains its installer artifact.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ArtifactSource {
        /// No binary artifact is staged (script handles installation directly).
        #[default]
        None,
        /// Downloaded and cached by `labd` from a configured HTTPS URL.
        Download,
        /// Uploaded by an administrator via direct `PUT` or resumable multipart/chunked upload.
        Upload,
    }

    /// Magic-byte verification mode enforced on downloaded or uploaded pack artifacts.
    ///
    /// Every mode except [`MagicCheck::None`] explicitly rejects HTML error pages.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum MagicCheck {
        /// Infer expected magic bytes from the file extension while rejecting HTML.
        #[default]
        Auto,
        /// Windows Installer package (OLE Compound File).
        Msi,
        /// macOS installer package (`xar!` archive).
        PkgXar,
        /// Linux ELF binary or `#!` script.
        ElfOrScript,
        /// ZIP archive (`PK\x03\x04`).
        Zip,
        /// Gzip-compressed tar archive (`\x1f\x8b`).
        TarGz,
        /// Any non-empty payload that does not look like an HTML error page.
        AnyNonHtml,
        /// Skip magic-byte inspection completely.
        None,
    }

    /// Lifecycle and health state of a software pack on one machine.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum HealthState {
        #[default]
        NotInstalled,
        Installing,
        Installed,
        Degraded,
        Failed,
    }

    /// Severity status of an individual check item in [`StructuredHealthResult`].
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum HealthCheckStatus {
        Ok,
        Warn,
        Error,
        Info,
    }

    /// One structured check item emitted by a pack's `health_check` hook.
    #[derive(Eq)]
    pub struct HealthCheckItem {
        /// Human-readable check name (e.g. `"Service: monitoring-agent"`).
        pub name: String,
        /// Outcome status for this check.
        pub status: HealthCheckStatus,
        /// Optional short detail string (e.g. version or service state).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub detail: Option<String>,
    }

    /// Tier-2 structured JSON health payload written to `$LAB_RESULT_FILE` (or stdout fallback)
    /// by a pack's `health_check` hook.
    ///
    /// Bounded to at most [`MAX_HEALTH_CHECKS`] (32) check items and [`MAX_HEALTH_JSON_BYTES`]
    /// (64 KiB) serialized JSON.
    pub struct StructuredHealthResult {
        /// Overall pack lifecycle state reported by the probe.
        pub state: HealthState,
        /// Whether the installed software is currently healthy.
        pub healthy: bool,
        /// Detected software version, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// Short human-readable summary of the health check outcome.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub summary: Option<String>,
        /// Signals that a deferred-start installation has now started and cleared its pending state.
        #[serde(default)]
        pub deferred_cleared: bool,
        /// Optional pack-specific structured details JSON.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "unknown", optional)]
        #[schema(value_type = Option<Object>)]
        pub details: Option<serde_json::Value>,
        /// Up to 32 structured per-component check items.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub checks: Vec<HealthCheckItem>,
    }

    /// Automatic health-recheck triggers configured on a [`PackManifest`].
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackHealthPolicy {
        /// Re-run `health_check` automatically after reverting a running VM snapshot (default `true`).
        #[serde(default = "default_true")]
        pub on_revert: bool,
        /// Re-run `health_check` automatically after machine boot (default `false`, throttled 30s).
        #[serde(default)]
        pub on_boot: bool,
    }

    /// Typed parameter definition used in pack manifests, Day-2 actions, and runbooks.
    #[serde(deny_unknown_fields)]
    pub struct ParamDef {
        /// Snake-case identifier (`^[a-z][a-z0-9_]{0,47}$`), exported as `LAB_PARAM_<KEY>`.
        pub key: String,
        /// Human-readable label shown in forms and CLI help.
        pub label: String,
        /// Value data type (`string`, `secret`, `bool`, `int`, or `enum`).
        #[serde(default)]
        pub kind: ParamKind,
        /// Whether a non-empty value must be supplied (or defaulted) before execution.
        #[serde(default)]
        pub required: bool,
        /// Scrub this parameter's value from logs, errors, health JSON, and bundles.
        /// Always enforced for `kind = "secret"`; opt-in for sensitive non-secrets.
        #[serde(default)]
        pub scrub: bool,
        /// Whether non-admin members may read this non-secret parameter's bound value.
        /// Never allowed for `kind = "secret"`.
        #[serde(default)]
        pub member_visible: bool,
        /// Optional default value (forbidden for `kind = "secret"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "unknown", optional)]
        #[schema(value_type = Option<Object>)]
        pub default: Option<serde_json::Value>,
        /// Allowed string choices when `kind = "enum"`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub values: Vec<String>,
        /// Optional regular expression validated on save and install.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pattern: Option<String>,
        /// Restrict this parameter to specific OS families (empty = applies to all OSes).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub os_only: Vec<OsFamily>,
        /// Another parameter key that must also be set whenever this parameter is provided.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub requires_param: Option<String>,
        /// Optional Markdown help text displayed alongside the parameter input.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub help_md: Option<String>,
    }

    /// Artifact acquisition, caching, and verification rules for one OS in a [`PackManifest`].
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackArtifactSpec {
        /// Default acquisition method (`none`, `download`, or `upload`).
        #[serde(default)]
        pub default_source: ArtifactSource,
        /// Default HTTPS URL when `default_source = "download"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub default_url: Option<String>,
        /// Filename used inside the guest run directory when the URL lacks a clean basename.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub fallback_filename: Option<String>,
        /// Download cache refresh interval in hours (default `24`).
        #[serde(default = "default_cache_ttl_hours")]
        pub cache_ttl_hours: u32,
        /// Magic-byte check enforced before caching or staging the artifact.
        #[serde(default)]
        pub magic_check: MagicCheck,
        /// Maximum allowed artifact size in bytes (default 512 MiB, hard cap 2 GiB).
        #[serde(default = "default_pack_artifact_max_bytes")]
        pub max_bytes: u64,
        /// Optional lowercase 64-hex SHA-256 pin verified on every download or upload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub sha256_pin: Option<String>,
        /// Remove the staged artifact from the guest after the hook finishes (default `true`).
        #[serde(default = "default_true")]
        pub guest_cleanup: bool,
    }

    /// Executable script hook specification used for lifecycle hooks, actions, log collection,
    /// and runbooks.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackHookSpec {
        /// Optional shell interpreter override (required on actions/runbooks; inherits OS default
        /// inside [`OsPackSpec`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shell: Option<PackShell>,
        /// Maximum execution time in seconds (defaults depend on hook role).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub timeout_secs: Option<u32>,
        /// Post-install health-check settling timeout in seconds (install hook only; default `90`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub post_check_wait_secs: Option<u32>,
        /// Whether the runner must stage the OS artifact into `$LAB_ARTIFACT` before execution.
        #[serde(default)]
        pub needs_artifact: bool,
        /// Script body executed inside the guest.
        pub script: String,
    }

    /// Per-OS script map used by [`PackActionDef`] and [`RunbookManifest`].
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct OsHookSpecs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub windows: Option<PackHookSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub linux: Option<PackHookSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mac_os: Option<PackHookSpec>,
    }

    /// Day-2 custom action defined on a [`PackManifest`].
    #[serde(deny_unknown_fields)]
    pub struct PackActionDef {
        /// URL-safe slug (`^[a-z0-9][a-z0-9-]{0,47}$`), unique within the pack.
        pub slug: String,
        /// Button/command label shown in the UI and CLI.
        pub label: String,
        /// Optional description of what the action does.
        #[serde(default)]
        pub description: String,
        /// Whether the UI should prompt for confirmation before running this action.
        #[serde(default)]
        pub confirm: bool,
        /// Whether the pack must currently be installed on the machine to run this action.
        #[serde(default = "default_true")]
        pub requires_installed: bool,
        /// Whether to trigger `health_check` automatically after the action completes.
        #[serde(default)]
        pub recheck_health: bool,
        /// Optional non-secret action parameters supplied at invocation time.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub params: Vec<ParamDef>,
        /// Per-OS script implementations for this action.
        #[serde(default)]
        pub os: OsHookSpecs,
    }

    /// Ordered Markdown checklist for [`PackMode::Guided`] installations.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct GuidedSpec {
        /// Ordered Markdown steps (up to 50 steps, 4,000 chars each).
        #[serde(default)]
        pub steps: Vec<String>,
    }

    /// Declarative filesystem path rule for hybrid log collection.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct LogPathRule {
        /// Root directory inside the guest to scan (symlink escapes outside `root` are refused).
        pub root: String,
        /// Allowed file extensions (e.g. `[".log", ".txt", ".json"]`); empty matches all extensions.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub extensions: Vec<String>,
        /// Also include rotated log suffixes (e.g. `*.log.1`, `*.log.gz`).
        #[serde(default)]
        pub include_rotated: bool,
        /// Optional maximum directory traversal depth.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_depth: Option<u32>,
        /// Optional regular expression matched against candidate file paths.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub path_regex: Option<String>,
    }

    /// Declarative Windows Event Log collector specification (`Get-WinEvent`).
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WindowsEventLogSpec {
        /// Relative path inside the diagnostic zip where events are written.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub output_file: Option<String>,
        /// Event provider names to query.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub providers: Vec<String>,
        /// Event log name globs to query (e.g. `"*MyAgent*"`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub log_name_globs: Vec<String>,
        /// Optional regex matching `Application` / `MsiInstaller` event messages.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub msi_match_regex: Option<String>,
        /// Maximum events captured per provider/log source (default `2500`).
        #[serde(default = "default_windows_event_log_max_events")]
        pub max_events_per_source: u32,
    }

    /// Declarative Linux `systemd` journal collector specification (`journalctl -u`).
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct JournaldLogSpec {
        /// Systemd unit glob patterns to collect (e.g. `["*myagent*"]`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub unit_patterns: Vec<String>,
        /// Maximum journal lines captured per matching unit (default `50000`).
        #[serde(default = "default_journald_max_lines")]
        pub max_lines_per_unit: u32,
    }

    /// Declarative macOS unified log collector specification (`/usr/bin/log show`).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct MacOsUnifiedLogSpec {
        /// Relative path inside the diagnostic zip where unified log output is written.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub output_file: Option<String>,
        /// Predicate string passed to `/usr/bin/log show --predicate`.
        pub predicate: String,
        /// Lookback duration window passed to `--last` (default `"24h"`).
        #[serde(default = "default_macos_unified_log_last")]
        pub last: String,
        /// Maximum bytes captured from unified log output (default 20 MiB).
        #[serde(default = "default_macos_unified_log_max_bytes")]
        pub max_bytes: u64,
    }

    /// OS-native diagnostic log collector settings under `logs.native`.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct NativeLogCollector {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub windows_event_log: Option<WindowsEventLogSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub journald: Option<JournaldLogSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub macos_unified_log: Option<MacOsUnifiedLogSpec>,
    }

    /// Hybrid 3-layer log collector specification for one OS in a [`PackManifest`].
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct LogCollectorSpec {
        /// Layer 1: declarative guest directories and globs (in addition to `$LAB_LOG_DIR`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub paths: Vec<LogPathRule>,
        /// Layer 2: declarative OS-native log source (Event Log, `journald`, or unified log).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub native: Option<NativeLogCollector>,
        /// Layer 3: optional custom collection script writing extra files into `$LAB_BUNDLE_DIR/custom/`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub script: Option<PackHookSpec>,
    }

    /// Complete per-OS implementation of a software pack.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct OsPackSpec {
        /// Installation mode for this OS (`automatic`, `guided`, or `off`).
        #[serde(default)]
        pub mode: PackMode,
        /// Default shell interpreter for hooks on this OS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shell: Option<PackShell>,
        /// Optional installer artifact source and verification rules.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub artifact: Option<PackArtifactSpec>,
        /// Install hook executed when installing the pack automatically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub install: Option<PackHookSpec>,
        /// Health-check hook reporting Tier-1 exit code and optional Tier-2 JSON result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub health_check: Option<PackHookSpec>,
        /// Optional hook executed by `MakeImage` inside `before-base-image` before OS generalization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pre_image_generalize: Option<PackHookSpec>,
        /// Uninstall hook removing the software from the guest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub uninstall: Option<PackHookSpec>,
        /// Hybrid diagnostic log collection configuration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub logs: Option<LogCollectorSpec>,
        /// Guided checklist steps (used when `mode = "guided"`, or as an admin-switchable fallback).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub guided: Option<GuidedSpec>,
    }

    /// Per-OS pack specifications keyed by OS family.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct OsPackSpecs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub windows: Option<OsPackSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub linux: Option<OsPackSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mac_os: Option<OsPackSpec>,
    }

    /// Canonical TOML v1 manifest for a reusable Software Pack (`.pack.toml`, zero secrets).
    #[serde(deny_unknown_fields)]
    pub struct PackManifest {
        /// Manifest schema version (must be `1`).
        pub schema_version: u32,
        /// Stable URL-safe identifier (`^[a-z0-9][a-z0-9-]{0,47}$`).
        pub slug: String,
        /// Display name shown in the UI and CLI.
        pub name: String,
        /// Pack definition version string (e.g. `"1.0.0"`).
        #[serde(default = "default_pack_version")]
        pub version: String,
        /// Grouping category (e.g. `"endpoint-agent"`, `"diagnostics"`, `"general"`).
        #[serde(default = "default_category")]
        pub category: String,
        /// Human-readable description of the software pack.
        #[serde(default)]
        pub description: String,
        /// Automatic health recheck triggers (`on_revert`, `on_boot`).
        #[serde(default)]
        pub health: PackHealthPolicy,
        /// Typed parameters bound via a [`PackProfile`] (or defaulted for stateless packs).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub params: Vec<ParamDef>,
        /// Install-time per-OS boolean/enum options.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub install_options: Vec<InstallOptionDef>,
        /// Per-OS install, uninstall, health, log, and generalization specifications.
        #[serde(default)]
        pub os: OsPackSpecs,
        /// Optional Day-2 custom actions.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub actions: Vec<PackActionDef>,
    }

    /// Canonical TOML v1 manifest for a standalone Runbook Script (`.runbook.toml`, zero secrets).
    #[serde(deny_unknown_fields)]
    pub struct RunbookManifest {
        /// Manifest schema version (must be `1`).
        pub schema_version: u32,
        /// Stable URL-safe identifier (`^[a-z0-9][a-z0-9-]{0,47}$`).
        pub slug: String,
        /// Display name shown in the UI and CLI.
        pub name: String,
        /// Runbook definition version string (e.g. `"1.0.0"`).
        #[serde(default = "default_pack_version")]
        pub version: String,
        /// Grouping category (e.g. `"diagnostics"`, `"maintenance"`, `"general"`).
        #[serde(default = "default_category")]
        pub category: String,
        /// Human-readable description of the runbook script.
        #[serde(default)]
        pub description: String,
        /// Whether to take an automatic `before-run-<slug>` safety snapshot before running.
        #[serde(default)]
        pub safety_snapshot: bool,
        /// Whether the UI should prompt for confirmation before executing this runbook.
        #[serde(default)]
        pub confirm: bool,
        /// Whether to capture files written to `$LAB_BUNDLE_DIR` as a downloadable zip.
        #[serde(default)]
        pub collect_bundle: bool,
        /// Typed parameters (secrets are stored separately in `runbook_secrets`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub params: Vec<ParamDef>,
        /// Per-OS script implementations.
        #[serde(default)]
        pub os: OsHookSpecs,
    }

    /// Cached or uploaded installer artifact attached to a pack (or profile override).
    #[derive(Eq)]
    pub struct PackArtifactInfo {
        pub id: Uuid,
        pub pack_id: Uuid,
        /// `None` for the pack default artifact; `Some(id)` for a profile-specific override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        pub os: OsFamily,
        pub source: ArtifactSource,
        pub file_name: String,
        /// Lowercase hex SHA-256 digest of the artifact payload.
        pub sha256: String,
        pub size_bytes: u64,
        /// Download source URL when `source == download`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub download_url: Option<String>,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub fetched_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
    }

    /// Full Software Pack record returned by `GET /api/packs/{id}`.
    pub struct SoftwarePack {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub version: String,
        pub category: String,
        pub source: PackSource,
        /// Validated manifest (script bodies stripped for non-admin callers).
        pub manifest: PackManifest,
        /// Pack-level cached/uploaded artifacts across OS families.
        #[serde(default)]
        pub artifacts: Vec<PackArtifactInfo>,
        /// Number of profiles bound to this pack.
        #[serde(default)]
        pub profile_count: u32,
        /// Number of machines with this pack recorded.
        #[serde(default)]
        pub machine_count: u32,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Compact Software Pack summary returned by `GET /api/packs`.
    #[derive(Eq)]
    pub struct SoftwarePackSummary {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub version: String,
        pub category: String,
        pub source: PackSource,
        /// OS families where `mode != off`.
        #[serde(default)]
        pub supported_os: Vec<OsFamily>,
        /// `true` when at least one required parameter has no default value.
        #[serde(default)]
        pub requires_profile: bool,
        #[serde(default)]
        pub profile_count: u32,
        #[serde(default)]
        pub machine_count: u32,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// `POST /api/packs` (admin human session only).
    #[serde(deny_unknown_fields)]
    pub struct CreatePackRequest {
        pub manifest: PackManifest,
    }

    /// `PATCH /api/packs/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdatePackRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub manifest: Option<PackManifest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub category: Option<String>,
    }

    /// Per-OS overrides stored on a [`PackProfile`].
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackOsOverride {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mode: Option<PackMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub artifact_source: Option<ArtifactSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub download_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub artifact_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub guided_steps: Option<Vec<String>>,
    }

    /// Per-OS profile override map stored in `pack_profiles.os_overrides_json`.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct PackOsOverrides {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub windows: Option<PackOsOverride>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub linux: Option<PackOsOverride>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mac_os: Option<PackOsOverride>,
    }

    /// Environment or tenant binding for a [`SoftwarePack`] (`GET /api/pack-profiles`).
    ///
    /// Sealed secrets are never returned here; only `secret_keys_set` indicates which secret
    /// parameters currently have values stored.
    pub struct PackProfile {
        pub id: Uuid,
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub name: String,
        /// Non-secret bound parameter values (members only see `member_visible = true` keys).
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
        /// Parameter keys whose sealed secret values are currently stored.
        #[serde(default)]
        pub secret_keys_set: Vec<String>,
        /// Per-parameter admin-authored Markdown help overrides.
        #[serde(default)]
        pub help_overrides: BTreeMap<String, String>,
        /// Per-OS mode, artifact, and guided-step overrides.
        #[serde(default)]
        pub os_overrides: PackOsOverrides,
        /// Profile-scoped artifact overrides, if any.
        #[serde(default)]
        pub artifacts: Vec<PackArtifactInfo>,
        /// Number of machines currently referencing this profile.
        #[serde(default)]
        pub machine_count: u32,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// `POST /api/pack-profiles` (admin human session only).
    #[serde(deny_unknown_fields)]
    pub struct CreatePackProfileRequest {
        pub pack_id: Uuid,
        pub name: String,
        /// Non-secret parameter values keyed by `ParamDef::key`.
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
        /// Plaintext secret values keyed by `ParamDef::key` (sealed individually with AEAD).
        #[serde(default)]
        pub secrets: BTreeMap<String, String>,
        /// Optional per-parameter org Markdown help overrides.
        #[serde(default)]
        pub help_overrides: BTreeMap<String, String>,
        /// Optional per-OS mode/artifact/guided overrides.
        #[serde(default)]
        pub os_overrides: PackOsOverrides,
    }

    /// `PATCH /api/pack-profiles/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdatePackProfileRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "Record<string, unknown>", optional)]
        #[schema(value_type = Option<Object>)]
        pub params: Option<BTreeMap<String, serde_json::Value>>,
        /// Secret keys to set or rotate (omitted keys keep their existing sealed values).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secrets: Option<BTreeMap<String, String>>,
        /// Secret parameter keys to delete from `pack_profile_secrets`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub clear_secrets: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub help_overrides: Option<BTreeMap<String, String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os_overrides: Option<PackOsOverrides>,
    }

    /// Response of `POST /api/pack-profiles/{id}/secrets/{key}/reveal` (admin human session only; audited).
    #[derive(Eq)]
    pub struct RevealPackSecretResponse {
        pub param_key: String,
        pub value: String,
    }

    /// Most recent collected diagnostic log zip for a machine pack.
    #[derive(Eq)]
    pub struct PackLogsInfo {
        pub job_id: Uuid,
        pub size_bytes: u64,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub collected_at: OffsetDateTime,
        /// Relative URL to download the scrubbed zip bundle.
        pub download_url: String,
    }

    /// One guided checklist step and its completion metadata for a machine pack.
    #[derive(Eq)]
    pub struct PackGuidedStepState {
        /// Zero-based step index.
        pub index: u32,
        /// Markdown instruction text.
        pub text: String,
        pub done: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub done_by: Option<String>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub done_at: Option<OffsetDateTime>,
    }

    /// Compact per-pack status embedded on machine listings and cards.
    #[derive(Eq)]
    pub struct MachinePackSummary {
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub pack_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_name: Option<String>,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub summary: Option<String>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub checked_at: Option<OffsetDateTime>,
    }

    /// Full per-pack state on one machine (`GET /api/machines/{id}/packs`).
    pub struct MachinePackDetail {
        pub machine_id: Uuid,
        pub pack_id: Uuid,
        pub pack_slug: String,
        pub pack_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_name: Option<String>,
        pub os: OsFamily,
        pub mode: PackMode,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub health: Option<StructuredHealthResult>,
        /// Install-time options used for this installation.
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
        /// Guided checklist steps (empty unless `mode == guided`).
        #[serde(default)]
        pub steps: Vec<PackGuidedStepState>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub installed_at: Option<OffsetDateTime>,
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub checked_at: Option<OffsetDateTime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub logs: Option<PackLogsInfo>,
        /// `true` when the machine's `clean` snapshot already contains this pack.
        #[serde(default)]
        pub in_clean_snapshot: bool,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Pack installation selection passed in `CreateMachineRequest.packs`.
    #[serde(deny_unknown_fields)]
    pub struct MachinePackInstallSpec {
        pub pack_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/install`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct InstallPackRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub options: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/actions/{action_slug}`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct RunPackActionRequest {
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/guided-step`: tick or untick one guided step.
    #[serde(deny_unknown_fields)]
    pub struct GuidedStepTickRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        /// Zero-based step index.
        pub step_index: u32,
        pub done: bool,
    }

    /// `POST /api/machines/{id}/packs/{pack_id}/guided-complete`: mark all guided steps done.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct GuidedPackCompleteRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
    }

    /// One pack baked into a custom base image (`images.baked_packs_json`).
    #[derive(Eq)]
    pub struct BakedPackInfo {
        pub pack_id: Uuid,
        pub pack_slug: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// `true` when `pre_image_generalize` or deferred-start prepared this pack for unique clone registration.
        #[serde(default)]
        pub ready_for_clones: bool,
    }

    /// One pack's recorded state inside a snapshot (`snapshot_meta.packs_snapshot_json`).
    #[derive(Eq)]
    pub struct SnapshotPackState {
        pub pack_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        pub state: HealthState,
        pub healthy: bool,
        #[serde(default)]
        pub deferred_start: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
    }

    /// Public API representation of a standalone Runbook Script (`GET /api/runbooks`).
    pub struct RunbookScript {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        pub description: String,
        pub category: String,
        pub source: PackSource,
        /// Validated manifest (script bodies stripped for non-admin callers).
        pub manifest: RunbookManifest,
        /// Secret parameter keys currently configured in `runbook_secrets`.
        #[serde(default)]
        pub secret_keys_set: Vec<String>,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// `POST /api/runbooks` (admin human session only).
    #[serde(deny_unknown_fields)]
    pub struct CreateRunbookRequest {
        pub manifest: RunbookManifest,
        /// Plaintext secret values keyed by `ParamDef::key` (sealed individually with AEAD).
        #[serde(default)]
        pub secrets: BTreeMap<String, String>,
    }

    /// `PATCH /api/runbooks/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateRunbookRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub manifest: Option<RunbookManifest>,
        /// Secret keys to set or rotate (omitted keys keep their existing sealed values).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secrets: Option<BTreeMap<String, String>>,
        /// Secret parameter keys to delete from `runbook_secrets`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub clear_secrets: Vec<String>,
    }

    /// `POST /api/machines/{id}/runbooks/{slug}/run`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct RunRunbookRequest {
        #[serde(default)]
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub params: BTreeMap<String, serde_json::Value>,
    }

    /// Execution result of a standalone runbook script.
    pub struct RunbookRunResult {
        pub job_id: Uuid,
        pub exit_code: i32,
        /// Scrubbed standard output captured from the runbook.
        pub stdout: String,
        /// Scrubbed standard error captured from the runbook.
        pub stderr: String,
        /// `true` if `stdout` or `stderr` was truncated.
        #[serde(default)]
        pub truncated: bool,
        /// Optional parsed structured JSON written to `$LAB_RESULT_FILE`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "unknown", optional)]
        #[schema(value_type = Option<Object>)]
        pub result: Option<serde_json::Value>,
        /// Relative download URL when the runbook produced a `$LAB_BUNDLE_DIR` diagnostic zip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub bundle_url: Option<String>,
        /// Size of the diagnostic zip bundle in bytes, if one was captured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub bundle_size_bytes: Option<u64>,
    }

    /// Query parameters for `PUT /api/packs/{id}/artifacts/{os}` and
    /// `PUT /api/pack-profiles/{id}/artifacts/{os}` (admin human session only).
    #[derive(Default, utoipa::IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct UploadPackArtifactQuery {
        /// Plain file name to keep for the uploaded artifact (e.g. `installer.msi`).
        pub file_name: String,
    }

    /// Optional JSON body for `POST /api/packs/{id}/artifacts/{os}/download` and
    /// `POST /api/pack-profiles/{id}/artifacts/{os}/download`.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct DownloadPackArtifactRequest {
        /// Optional HTTPS download URL override (defaults to profile override or manifest `default_url`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub url: Option<String>,
    }

    /// JSON wrapper accepted by `POST /api/packs/import` and `POST /api/runbooks/import`
    /// (in addition to raw TOML bodies).
    #[serde(deny_unknown_fields)]
    pub struct ImportTomlRequest {
        /// Raw `.pack.toml` or `.runbook.toml` manifest document.
        pub toml: String,
    }

    /// Response of `POST /api/packs/sync` (admin human session only).
    #[derive(Default, Eq)]
    pub struct PackSyncResponse {
        /// Pack slugs synced from `packs_dir`.
        #[serde(default)]
        pub synced_packs: Vec<String>,
        /// Runbook slugs synced from `packs_dir`.
        #[serde(default)]
        pub synced_runbooks: Vec<String>,
        /// Previously GitOps-managed pack slugs removed because their file is gone.
        #[serde(default)]
        pub removed_packs: Vec<String>,
        /// Previously GitOps-managed runbook slugs removed because their file is gone.
        #[serde(default)]
        pub removed_runbooks: Vec<String>,
    }
}

/// Install-time option definition (per-OS boolean or enum exported as `LAB_OPT_<KEY>`).
///
/// Accepts both canonical `os_only` and legacy TOML alias `os` during deserialization while always
/// serializing `os_only`.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS, utoipa::ToSchema, PartialEq)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
pub struct InstallOptionDef {
    /// Snake-case identifier (`^[a-z][a-z0-9_]{0,47}$`), exported as `LAB_OPT_<KEY>`.
    pub key: String,
    /// Human-readable label shown in the install dialog and wizard.
    pub label: String,
    /// Option type (`bool` or `enum`).
    #[serde(default)]
    pub kind: ParamKind,
    /// Optional default value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "unknown", optional)]
    #[schema(value_type = Option<Object>)]
    pub default: Option<serde_json::Value>,
    /// Allowed string choices when `kind = "enum"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// Restrict this option to specific OS families (also accepts `os` when deserializing TOML).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub os_only: Vec<OsFamily>,
    /// When enabled, marks the installation `deferred_start = true` so a stopped service
    /// renders as waiting for next boot rather than unhealthy.
    #[serde(default)]
    pub defer_start: bool,
    /// Optional Markdown help text displayed alongside the option input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub help_md: Option<String>,
}

impl<'de> serde::Deserialize<'de> for InstallOptionDef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct InstallOptionDefWire {
            key: String,
            label: String,
            #[serde(default)]
            kind: ParamKind,
            #[serde(default)]
            default: Option<serde_json::Value>,
            #[serde(default)]
            values: Vec<String>,
            #[serde(default, alias = "os")]
            os_only: Vec<OsFamily>,
            #[serde(default)]
            defer_start: bool,
            #[serde(default)]
            help_md: Option<String>,
        }

        let wire = InstallOptionDefWire::deserialize(deserializer)?;
        Ok(Self {
            key: wire.key,
            label: wire.label,
            kind: wire.kind,
            default: wire.default,
            values: wire.values,
            os_only: wire.os_only,
            defer_start: wire.defer_start,
            help_md: wire.help_md,
        })
    }
}

impl Default for PackHealthPolicy {
    fn default() -> Self {
        Self {
            on_revert: true,
            on_boot: false,
        }
    }
}

impl Default for PackArtifactSpec {
    fn default() -> Self {
        Self {
            default_source: ArtifactSource::None,
            default_url: None,
            fallback_filename: None,
            cache_ttl_hours: DEFAULT_CACHE_TTL_HOURS,
            magic_check: MagicCheck::Auto,
            max_bytes: DEFAULT_PACK_ARTIFACT_MAX_BYTES,
            sha256_pin: None,
            guest_cleanup: true,
        }
    }
}

impl PackShell {
    /// Wire name (`"powershell"`, `"sh"`, `"bash"`, or `"pwsh"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Powershell => "powershell",
            Self::Sh => "sh",
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
        }
    }

    /// Whether this shell interpreter is valid for `os`.
    pub const fn is_compatible_with(self, os: OsFamily) -> bool {
        match (self, os) {
            (Self::Powershell | Self::Pwsh, OsFamily::Windows)
            | (Self::Sh | Self::Bash | Self::Pwsh, OsFamily::Linux | OsFamily::MacOs) => true,
            (Self::Sh | Self::Bash, OsFamily::Windows)
            | (Self::Powershell, OsFamily::Linux | OsFamily::MacOs) => false,
        }
    }
}

impl ParamDef {
    /// Effective scrub flag: always `true` for [`ParamKind::Secret`], otherwise [`Self::scrub`].
    pub const fn effective_scrub(&self) -> bool {
        self.scrub || matches!(self.kind, ParamKind::Secret)
    }
}

impl OsPackSpecs {
    /// Look up the pack specification for `os`.
    pub const fn get(&self, os: OsFamily) -> Option<&OsPackSpec> {
        match os {
            OsFamily::Windows => self.windows.as_ref(),
            OsFamily::Linux => self.linux.as_ref(),
            OsFamily::MacOs => self.mac_os.as_ref(),
        }
    }

    /// Look up a mutable pack specification for `os`.
    pub const fn get_mut(&mut self, os: OsFamily) -> Option<&mut OsPackSpec> {
        match os {
            OsFamily::Windows => self.windows.as_mut(),
            OsFamily::Linux => self.linux.as_mut(),
            OsFamily::MacOs => self.mac_os.as_mut(),
        }
    }

    /// Return the ordered list of OS families where this pack is enabled (`mode != off`).
    pub fn supported_os(&self) -> Vec<OsFamily> {
        [
            (OsFamily::Windows, self.windows.as_ref()),
            (OsFamily::Linux, self.linux.as_ref()),
            (OsFamily::MacOs, self.mac_os.as_ref()),
        ]
        .into_iter()
        .filter_map(|(os, spec)| spec.filter(|s| s.mode != PackMode::Off).map(|_| os))
        .collect()
    }

    fn entries(&self) -> [(OsFamily, &'static str, Option<&OsPackSpec>); 3] {
        [
            (OsFamily::Windows, "os.windows", self.windows.as_ref()),
            (OsFamily::Linux, "os.linux", self.linux.as_ref()),
            (OsFamily::MacOs, "os.mac_os", self.mac_os.as_ref()),
        ]
    }
}

impl OsHookSpecs {
    /// Look up the hook specification for `os`.
    pub const fn get(&self, os: OsFamily) -> Option<&PackHookSpec> {
        match os {
            OsFamily::Windows => self.windows.as_ref(),
            OsFamily::Linux => self.linux.as_ref(),
            OsFamily::MacOs => self.mac_os.as_ref(),
        }
    }

    /// Return the ordered list of OS families that define a script hook.
    pub fn supported_os(&self) -> Vec<OsFamily> {
        [
            (OsFamily::Windows, self.windows.as_ref()),
            (OsFamily::Linux, self.linux.as_ref()),
            (OsFamily::MacOs, self.mac_os.as_ref()),
        ]
        .into_iter()
        .filter_map(|(os, hook)| hook.map(|_| os))
        .collect()
    }

    fn entries(&self) -> [(OsFamily, &'static str, Option<&PackHookSpec>); 3] {
        [
            (OsFamily::Windows, "windows", self.windows.as_ref()),
            (OsFamily::Linux, "linux", self.linux.as_ref()),
            (OsFamily::MacOs, "mac_os", self.mac_os.as_ref()),
        ]
    }

    fn strip_scripts(&mut self) {
        for hook in [&mut self.windows, &mut self.linux, &mut self.mac_os]
            .into_iter()
            .flatten()
        {
            hook.script.clear();
        }
    }
}

impl PackOsOverrides {
    /// Look up the profile override for `os`.
    pub const fn get(&self, os: OsFamily) -> Option<&PackOsOverride> {
        match os {
            OsFamily::Windows => self.windows.as_ref(),
            OsFamily::Linux => self.linux.as_ref(),
            OsFamily::MacOs => self.mac_os.as_ref(),
        }
    }
}

impl StructuredHealthResult {
    /// Parse a Tier-2 JSON health result while enforcing the 64 KiB payload cap and 32-check limit.
    pub fn from_json_bounded(raw: &str) -> LabResult<Self> {
        if raw.len() > MAX_HEALTH_JSON_BYTES {
            return Err(LabError::invalid(
                format!(
                    "health check JSON payload exceeds maximum size of {MAX_HEALTH_JSON_BYTES} bytes"
                ),
                Some("Trim large details or reduce the number of health check items."),
            ));
        }
        let parsed: Self = serde_json::from_str(raw).map_err(|e| {
            LabError::invalid(
                format!("invalid structured health check JSON: {e}"),
                Some(
                    "Ensure $LAB_RESULT_FILE contains valid JSON matching StructuredHealthResult.",
                ),
            )
        })?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Enforce the `<= 32` check item limit and `<= 64 KiB` serialized JSON cap.
    pub fn validate(&self) -> LabResult<()> {
        if self.checks.len() > MAX_HEALTH_CHECKS {
            return Err(LabError::invalid(
                format!(
                    "health check reported {} items (maximum is {MAX_HEALTH_CHECKS})",
                    self.checks.len()
                ),
                Some("Return at most 32 items in checks[]."),
            )
            .on_field("checks"));
        }
        let encoded = serde_json::to_vec(self).map_err(|e| {
            LabError::invalid(
                format!("failed to serialize health check result: {e}"),
                None,
            )
        })?;
        if encoded.len() > MAX_HEALTH_JSON_BYTES {
            return Err(LabError::invalid(
                format!(
                    "health check JSON payload is {} bytes (maximum is {MAX_HEALTH_JSON_BYTES} bytes)",
                    encoded.len()
                ),
                Some("Reduce details or check detail text so serialized JSON stays under 64 KiB."),
            ));
        }
        Ok(())
    }
}

/// Validate a pack, action, or runbook slug (`^[a-z0-9][a-z0-9-]{0,47}$`).
pub fn validate_slug(slug: &str) -> LabResult<()> {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SLUG_LEN {
        return Err(LabError::invalid(
            format!("slug must be 1 to {MAX_SLUG_LEN} characters"),
            Some(
                "Use lowercase ASCII letters, digits, and hyphens starting with a letter or digit.",
            ),
        )
        .on_field("slug"));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(LabError::invalid(
            format!("slug '{slug}' must start with a lowercase letter or digit"),
            Some("Use lowercase ASCII letters, digits, and hyphens (e.g. 'my-pack')."),
        )
        .on_field("slug"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(LabError::invalid(
            format!("slug '{slug}' contains invalid characters"),
            Some("Only lowercase ASCII letters, digits, and '-' are allowed."),
        )
        .on_field("slug"));
    }
    Ok(())
}

/// Validate a parameter or install-option key (`^[a-z][a-z0-9_]{0,47}$`).
pub fn validate_param_key(key: &str) -> LabResult<()> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PARAM_KEY_LEN {
        return Err(LabError::invalid(
            format!("parameter key must be 1 to {MAX_PARAM_KEY_LEN} characters"),
            Some("Use lowercase ASCII letters, digits, and underscores starting with a letter."),
        )
        .on_field("key"));
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(LabError::invalid(
            format!("parameter key '{key}' must start with a lowercase letter"),
            Some("Use snake_case ASCII identifiers (e.g. 'api_endpoint')."),
        )
        .on_field("key"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(LabError::invalid(
            format!("parameter key '{key}' contains invalid characters"),
            Some("Only lowercase ASCII letters, digits, and '_' are allowed."),
        )
        .on_field("key"));
    }
    Ok(())
}

fn validate_regex(pattern: &str, field: &str) -> LabResult<regex::Regex> {
    if pattern.is_empty() || pattern.len() > MAX_REGEX_PATTERN_LEN {
        return Err(LabError::invalid(
            format!("regex pattern must be 1 to {MAX_REGEX_PATTERN_LEN} bytes"),
            None,
        )
        .on_field(field));
    }
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_COMPILED_SIZE)
        .build()
        .map_err(|e| {
            LabError::invalid(
                format!("invalid regular expression: {e}"),
                Some("Fix the regex syntax or simplify the pattern."),
            )
            .on_field(field)
        })
}

fn validate_relative_zip_path(path: &str, field: &str) -> LabResult<()> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(LabError::invalid("output_file cannot be empty", None).on_field(field));
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\0')
        || trimmed
            .split(['/', '\\'])
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(LabError::invalid(
            format!("output_file '{path}' must be a clean relative path without '..'"),
            Some("Use a relative path like 'Event Log/events.txt'."),
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_safe_filename(name: &str, field: &str) -> LabResult<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(LabError::invalid(
            format!("fallback_filename '{name}' must be a plain file name without path separators"),
            None,
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_sha256_hex(hex_str: &str, field: &str) -> LabResult<()> {
    if hex_str.len() != 64 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            "sha256_pin must be exactly 64 hexadecimal characters",
            None,
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_param_list(
    params: &[ParamDef],
    field_prefix: &str,
    allow_secret: bool,
) -> LabResult<()> {
    let mut seen = HashSet::with_capacity(params.len());
    for (idx, param) in params.iter().enumerate() {
        let pf = format!("{field_prefix}[{idx}]");
        validate_param_key(&param.key).map_err(|e| e.on_field(&format!("{pf}.key")))?;
        if !seen.insert(param.key.as_str()) {
            return Err(LabError::invalid(
                format!("duplicate parameter key '{}'", param.key),
                None,
            )
            .on_field(&format!("{pf}.key")));
        }
        if param.label.trim().is_empty() {
            return Err(LabError::invalid("parameter label cannot be empty", None)
                .on_field(&format!("{pf}.label")));
        }
        if !allow_secret && param.kind == ParamKind::Secret {
            return Err(LabError::invalid(
                format!("secret parameter '{}' is not allowed here", param.key),
                Some("Action parameters must be non-secret; store secrets on a PackProfile."),
            )
            .on_field(&format!("{pf}.kind")));
        }
        if param.kind == ParamKind::Secret && param.member_visible {
            return Err(LabError::invalid(
                format!("secret parameter '{}' cannot be member_visible", param.key),
                None,
            )
            .on_field(&format!("{pf}.member_visible")));
        }
        if param.kind == ParamKind::Secret && param.default.is_some() {
            return Err(LabError::invalid(
                format!(
                    "secret parameter '{}' cannot define a default value in a manifest",
                    param.key
                ),
                Some("Bind secret values in a PackProfile or runbook secret store instead."),
            )
            .on_field(&format!("{pf}.default")));
        }

        let compiled_pattern = match param.pattern.as_deref() {
            Some(pat) => Some(validate_regex(pat, &format!("{pf}.pattern"))?),
            None => None,
        };

        if param.kind == ParamKind::Enum {
            if param.values.is_empty() {
                return Err(LabError::invalid(
                    format!(
                        "enum parameter '{}' must define at least one value",
                        param.key
                    ),
                    None,
                )
                .on_field(&format!("{pf}.values")));
            }
            let mut seen_vals = HashSet::with_capacity(param.values.len());
            for val in &param.values {
                if val.is_empty() || !seen_vals.insert(val.as_str()) {
                    return Err(LabError::invalid(
                        format!(
                            "enum parameter '{}' has an empty or duplicate value '{val}'",
                            param.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
            }
        } else if !param.values.is_empty() {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' only allows 'values' when kind is 'enum'",
                    param.key
                ),
                None,
            )
            .on_field(&format!("{pf}.values")));
        }

        if let Some(default_val) = &param.default {
            validate_value_for_kind(
                default_val,
                param.kind,
                &param.values,
                compiled_pattern.as_ref(),
                &format!("{pf}.default"),
            )?;
        }

        if let Some(req) = param.requires_param.as_deref() {
            validate_param_key(req).map_err(|e| e.on_field(&format!("{pf}.requires_param")))?;
            if req == param.key {
                return Err(LabError::invalid(
                    format!("parameter '{}' cannot require itself", param.key),
                    None,
                )
                .on_field(&format!("{pf}.requires_param")));
            }
        }
    }

    // Verify all `requires_param` targets exist and contain no cycles.
    let deps: HashMap<&str, &str> = params
        .iter()
        .filter_map(|p| p.requires_param.as_deref().map(|req| (p.key.as_str(), req)))
        .collect();
    for (idx, param) in params.iter().enumerate() {
        let Some(req) = param.requires_param.as_deref() else {
            continue;
        };
        let field = format!("{field_prefix}[{idx}].requires_param");
        if !seen.contains(req) {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' requires unknown parameter '{req}'",
                    param.key
                ),
                None,
            )
            .on_field(&field));
        }
        let mut cursor = req;
        let mut visited = BTreeSet::new();
        visited.insert(param.key.as_str());
        while let Some(&next) = deps.get(cursor) {
            if !visited.insert(cursor) {
                return Err(LabError::invalid(
                    format!(
                        "parameter '{}' has a cyclic requires_param chain",
                        param.key
                    ),
                    None,
                )
                .on_field(&field));
            }
            cursor = next;
        }
        if !visited.insert(cursor) {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' has a cyclic requires_param chain",
                    param.key
                ),
                None,
            )
            .on_field(&field));
        }
    }

    Ok(())
}

fn validate_value_for_kind(
    value: &serde_json::Value,
    kind: ParamKind,
    enum_values: &[String],
    pattern: Option<&regex::Regex>,
    field: &str,
) -> LabResult<()> {
    match kind {
        ParamKind::String | ParamKind::Secret => {
            let Some(s) = value.as_str() else {
                return Err(
                    LabError::invalid("default value must be a string", None).on_field(field)
                );
            };
            if let Some(re) = pattern
                && !re.is_match(s)
            {
                return Err(LabError::invalid(
                    format!("default value '{s}' does not match pattern"),
                    None,
                )
                .on_field(field));
            }
        }
        ParamKind::Bool => {
            if !value.is_boolean() {
                return Err(
                    LabError::invalid("default value must be a boolean", None).on_field(field)
                );
            }
        }
        ParamKind::Int => {
            if !(value.is_i64() || value.is_u64()) {
                return Err(
                    LabError::invalid("default value must be an integer", None).on_field(field)
                );
            }
        }
        ParamKind::Enum => {
            let Some(s) = value.as_str() else {
                return Err(
                    LabError::invalid("enum default value must be a string", None).on_field(field),
                );
            };
            if !enum_values.iter().any(|allowed| allowed == s) {
                return Err(LabError::invalid(
                    format!("default value '{s}' is not in allowed enum values"),
                    None,
                )
                .on_field(field));
            }
        }
    }
    Ok(())
}

fn validate_install_options(options: &[InstallOptionDef]) -> LabResult<()> {
    let mut seen = HashSet::with_capacity(options.len());
    for (idx, opt) in options.iter().enumerate() {
        let pf = format!("install_options[{idx}]");
        validate_param_key(&opt.key).map_err(|e| e.on_field(&format!("{pf}.key")))?;
        if !seen.insert(opt.key.as_str()) {
            return Err(LabError::invalid(
                format!("duplicate install option key '{}'", opt.key),
                None,
            )
            .on_field(&format!("{pf}.key")));
        }
        if opt.label.trim().is_empty() {
            return Err(
                LabError::invalid("install option label cannot be empty", None)
                    .on_field(&format!("{pf}.label")),
            );
        }
        match opt.kind {
            ParamKind::Bool => {
                if !opt.values.is_empty() {
                    return Err(LabError::invalid(
                        format!(
                            "boolean install option '{}' cannot specify enum values",
                            opt.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
            }
            ParamKind::Enum => {
                if opt.defer_start {
                    return Err(LabError::invalid(
                        format!(
                            "install option '{}' with defer_start = true must have kind = \"bool\"",
                            opt.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.defer_start")));
                }
                if opt.values.is_empty() {
                    return Err(LabError::invalid(
                        format!("enum install option '{}' must define values", opt.key),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
                let mut seen_vals = HashSet::with_capacity(opt.values.len());
                for val in &opt.values {
                    if val.is_empty() || !seen_vals.insert(val.as_str()) {
                        return Err(LabError::invalid(
                            format!(
                                "enum install option '{}' has an empty or duplicate value '{val}'",
                                opt.key
                            ),
                            None,
                        )
                        .on_field(&format!("{pf}.values")));
                    }
                }
            }
            ParamKind::String | ParamKind::Secret | ParamKind::Int => {
                return Err(LabError::invalid(
                    format!(
                        "install option '{}' must have kind 'bool' or 'enum'",
                        opt.key
                    ),
                    Some("Use [[params]] for string, int, or secret values."),
                )
                .on_field(&format!("{pf}.kind")));
            }
        }
        if let Some(default_val) = &opt.default {
            validate_value_for_kind(
                default_val,
                opt.kind,
                &opt.values,
                None,
                &format!("{pf}.default"),
            )?;
        }
    }
    Ok(())
}

fn validate_hook(
    hook: &PackHookSpec,
    os: OsFamily,
    default_shell: Option<PackShell>,
    field_prefix: &str,
) -> LabResult<()> {
    if hook.script.trim().is_empty() {
        return Err(LabError::invalid("hook script cannot be empty", None)
            .on_field(&format!("{field_prefix}.script")));
    }
    let Some(effective_shell) = hook.shell.or(default_shell) else {
        return Err(LabError::invalid(
            "hook requires a shell interpreter (set 'shell' on the hook or parent OS spec)",
            None,
        )
        .on_field(&format!("{field_prefix}.shell")));
    };
    if !effective_shell.is_compatible_with(os) {
        return Err(LabError::invalid(
            format!(
                "shell '{}' is not compatible with target OS '{os:?}'",
                effective_shell.as_str()
            ),
            Some("Use 'powershell'/'pwsh' on Windows and 'sh'/'bash'/'pwsh' on Linux or macOS."),
        )
        .on_field(&format!("{field_prefix}.shell")));
    }
    if let Some(t) = hook.timeout_secs
        && (t == 0 || t > MAX_HOOK_TIMEOUT_SECS)
    {
        return Err(LabError::invalid(
            format!("timeout_secs must be between 1 and {MAX_HOOK_TIMEOUT_SECS}"),
            None,
        )
        .on_field(&format!("{field_prefix}.timeout_secs")));
    }
    if let Some(w) = hook.post_check_wait_secs
        && w > MAX_POST_CHECK_WAIT_SECS
    {
        return Err(LabError::invalid(
            format!("post_check_wait_secs cannot exceed {MAX_POST_CHECK_WAIT_SECS}"),
            None,
        )
        .on_field(&format!("{field_prefix}.post_check_wait_secs")));
    }
    Ok(())
}

fn validate_guided(
    guided: &GuidedSpec,
    require_non_empty: bool,
    field_prefix: &str,
) -> LabResult<()> {
    if require_non_empty && guided.steps.is_empty() {
        return Err(
            LabError::invalid("guided mode requires at least one step", None)
                .on_field(&format!("{field_prefix}.steps")),
        );
    }
    if guided.steps.len() > MAX_GUIDED_STEPS {
        return Err(LabError::invalid(
            format!("guided checklist cannot exceed {MAX_GUIDED_STEPS} steps"),
            None,
        )
        .on_field(&format!("{field_prefix}.steps")));
    }
    for (idx, step) in guided.steps.iter().enumerate() {
        if step.trim().is_empty() {
            return Err(
                LabError::invalid(format!("guided step {idx} cannot be empty"), None)
                    .on_field(&format!("{field_prefix}.steps[{idx}]")),
            );
        }
        if step.chars().count() > MAX_GUIDED_STEP_CHARS {
            return Err(LabError::invalid(
                format!("guided step {idx} exceeds {MAX_GUIDED_STEP_CHARS} characters"),
                None,
            )
            .on_field(&format!("{field_prefix}.steps[{idx}]")));
        }
    }
    Ok(())
}

fn validate_artifact(artifact: &PackArtifactSpec, field_prefix: &str) -> LabResult<()> {
    if artifact.max_bytes == 0 || artifact.max_bytes > MAX_PACK_ARTIFACT_BYTES {
        return Err(LabError::invalid(
            format!("artifact max_bytes must be between 1 and {MAX_PACK_ARTIFACT_BYTES} (2 GiB)"),
            None,
        )
        .on_field(&format!("{field_prefix}.max_bytes")));
    }
    if let Some(url) = artifact.default_url.as_deref() {
        let trimmed = url.trim();
        if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
            return Err(LabError::invalid(
                "artifact default_url must start with 'https://' or 'http://'",
                None,
            )
            .on_field(&format!("{field_prefix}.default_url")));
        }
    }
    if let Some(name) = artifact.fallback_filename.as_deref() {
        validate_safe_filename(name, &format!("{field_prefix}.fallback_filename"))?;
    }
    if let Some(pin) = artifact.sha256_pin.as_deref() {
        validate_sha256_hex(pin, &format!("{field_prefix}.sha256_pin"))?;
    }
    Ok(())
}

fn validate_logs(
    logs: &LogCollectorSpec,
    os: OsFamily,
    default_shell: Option<PackShell>,
    field_prefix: &str,
) -> LabResult<()> {
    for (idx, rule) in logs.paths.iter().enumerate() {
        let pf = format!("{field_prefix}.paths[{idx}]");
        if rule.root.trim().is_empty() {
            return Err(
                LabError::invalid("log path rule root cannot be empty", None)
                    .on_field(&format!("{pf}.root")),
            );
        }
        if let Some(depth) = rule.max_depth
            && depth == 0
        {
            return Err(
                LabError::invalid("log path rule max_depth must be at least 1", None)
                    .on_field(&format!("{pf}.max_depth")),
            );
        }
        if let Some(pat) = rule.path_regex.as_deref() {
            validate_regex(pat, &format!("{pf}.path_regex"))?;
        }
    }

    if let Some(native) = &logs.native {
        if let Some(win) = &native.windows_event_log {
            let pf = format!("{field_prefix}.native.windows_event_log");
            if os != OsFamily::Windows {
                return Err(LabError::invalid(
                    "windows_event_log collector is only valid under os.windows",
                    None,
                )
                .on_field(&pf));
            }
            if let Some(out) = win.output_file.as_deref() {
                validate_relative_zip_path(out, &format!("{pf}.output_file"))?;
            }
            if let Some(pat) = win.msi_match_regex.as_deref() {
                validate_regex(pat, &format!("{pf}.msi_match_regex"))?;
            }
            if win.max_events_per_source == 0 {
                return Err(
                    LabError::invalid("max_events_per_source must be at least 1", None)
                        .on_field(&format!("{pf}.max_events_per_source")),
                );
            }
        }
        if let Some(jd) = &native.journald {
            let pf = format!("{field_prefix}.native.journald");
            if os != OsFamily::Linux {
                return Err(LabError::invalid(
                    "journald collector is only valid under os.linux",
                    None,
                )
                .on_field(&pf));
            }
            if jd.unit_patterns.is_empty() || jd.unit_patterns.iter().any(|u| u.trim().is_empty()) {
                return Err(LabError::invalid(
                    "journald unit_patterns must contain at least one non-empty pattern",
                    None,
                )
                .on_field(&format!("{pf}.unit_patterns")));
            }
            if jd.max_lines_per_unit == 0 {
                return Err(
                    LabError::invalid("max_lines_per_unit must be at least 1", None)
                        .on_field(&format!("{pf}.max_lines_per_unit")),
                );
            }
        }
        if let Some(mac) = &native.macos_unified_log {
            let pf = format!("{field_prefix}.native.macos_unified_log");
            if os != OsFamily::MacOs {
                return Err(LabError::invalid(
                    "macos_unified_log collector is only valid under os.mac_os",
                    None,
                )
                .on_field(&pf));
            }
            if let Some(out) = mac.output_file.as_deref() {
                validate_relative_zip_path(out, &format!("{pf}.output_file"))?;
            }
            if mac.predicate.trim().is_empty() {
                return Err(
                    LabError::invalid("macos_unified_log predicate cannot be empty", None)
                        .on_field(&format!("{pf}.predicate")),
                );
            }
            if mac.last.trim().is_empty() {
                return Err(LabError::invalid(
                    "macos_unified_log last window cannot be empty",
                    None,
                )
                .on_field(&format!("{pf}.last")));
            }
            if mac.max_bytes == 0 {
                return Err(LabError::invalid(
                    "macos_unified_log max_bytes must be at least 1",
                    None,
                )
                .on_field(&format!("{pf}.max_bytes")));
            }
        }
    }

    if let Some(script) = &logs.script {
        validate_hook(script, os, default_shell, &format!("{field_prefix}.script"))?;
    }

    Ok(())
}

fn validate_os_pack_spec(spec: &OsPackSpec, os: OsFamily, field_prefix: &str) -> LabResult<()> {
    if let Some(shell) = spec.shell
        && !shell.is_compatible_with(os)
    {
        return Err(LabError::invalid(
            format!(
                "shell '{}' is not compatible with target OS '{os:?}'",
                shell.as_str()
            ),
            None,
        )
        .on_field(&format!("{field_prefix}.shell")));
    }

    if let Some(artifact) = &spec.artifact {
        validate_artifact(artifact, &format!("{field_prefix}.artifact"))?;
    }

    match spec.mode {
        PackMode::Automatic => {
            let Some(install) = &spec.install else {
                return Err(LabError::invalid(
                    format!("{field_prefix} uses automatic mode and must define an install hook"),
                    None,
                )
                .on_field(&format!("{field_prefix}.install")));
            };
            if install.needs_artifact {
                let has_artifact = spec
                    .artifact
                    .as_ref()
                    .is_some_and(|a| a.default_source != ArtifactSource::None);
                if !has_artifact {
                    return Err(LabError::invalid(
                        format!(
                            "{field_prefix}.install sets needs_artifact = true without an artifact source"
                        ),
                        Some("Configure [os.<family>.artifact] with default_source = \"download\" or \"upload\"."),
                    )
                    .on_field(&format!("{field_prefix}.artifact")));
                }
            }
        }
        PackMode::Guided => {
            let Some(guided) = &spec.guided else {
                return Err(LabError::invalid(
                    format!("{field_prefix} uses guided mode and must define guided steps"),
                    None,
                )
                .on_field(&format!("{field_prefix}.guided")));
            };
            validate_guided(guided, true, &format!("{field_prefix}.guided"))?;
        }
        PackMode::Off => {}
    }

    if let Some(install) = &spec.install {
        validate_hook(install, os, spec.shell, &format!("{field_prefix}.install"))?;
    }
    if let Some(health) = &spec.health_check {
        validate_hook(
            health,
            os,
            spec.shell,
            &format!("{field_prefix}.health_check"),
        )?;
    }
    if let Some(gen_hook) = &spec.pre_image_generalize {
        validate_hook(
            gen_hook,
            os,
            spec.shell,
            &format!("{field_prefix}.pre_image_generalize"),
        )?;
    }
    if let Some(uninstall) = &spec.uninstall {
        validate_hook(
            uninstall,
            os,
            spec.shell,
            &format!("{field_prefix}.uninstall"),
        )?;
    }
    if let Some(guided) = &spec.guided {
        validate_guided(guided, false, &format!("{field_prefix}.guided"))?;
    }
    if let Some(logs) = &spec.logs {
        validate_logs(logs, os, spec.shell, &format!("{field_prefix}.logs"))?;
    }

    Ok(())
}

impl PackManifest {
    /// Parse a `.pack.toml` string into a [`PackManifest`].
    pub fn from_toml(input: &str) -> LabResult<Self> {
        toml::from_str(input).map_err(|e| {
            LabError::invalid(
                format!("failed to parse pack TOML manifest: {e}"),
                Some("Verify the manifest follows schema_version = 1 TOML syntax."),
            )
        })
    }

    /// Serialize this [`PackManifest`] into canonical pretty-printed TOML.
    pub fn to_toml(&self) -> LabResult<String> {
        toml::to_string_pretty(self).map_err(|e| {
            LabError::invalid(
                format!("failed to serialize pack manifest to TOML: {e}"),
                None,
            )
        })
    }

    /// Perform strict structural and semantic validation on this pack manifest.
    pub fn validate(&self) -> LabResult<()> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(LabError::invalid(
                format!(
                    "unsupported pack schema_version {} (expected {MANIFEST_SCHEMA_VERSION})",
                    self.schema_version
                ),
                None,
            )
            .on_field("schema_version"));
        }
        validate_slug(&self.slug)?;
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err(
                LabError::invalid("pack name must be 1 to 128 characters", None).on_field("name"),
            );
        }
        if self.version.trim().is_empty() || self.version.len() > 64 {
            return Err(
                LabError::invalid("pack version must be 1 to 64 characters", None)
                    .on_field("version"),
            );
        }
        if self.category.trim().is_empty() || self.category.len() > 64 {
            return Err(
                LabError::invalid("pack category must be 1 to 64 characters", None)
                    .on_field("category"),
            );
        }

        validate_param_list(&self.params, "params", true)?;
        validate_install_options(&self.install_options)?;

        for (os, prefix, spec) in self.os.entries() {
            if let Some(spec) = spec {
                validate_os_pack_spec(spec, os, prefix)?;
            }
        }

        let mut seen_actions = HashSet::with_capacity(self.actions.len());
        for (idx, action) in self.actions.iter().enumerate() {
            let pf = format!("actions[{idx}]");
            validate_slug(&action.slug).map_err(|e| e.on_field(&format!("{pf}.slug")))?;
            if !seen_actions.insert(action.slug.as_str()) {
                return Err(LabError::invalid(
                    format!("duplicate action slug '{}'", action.slug),
                    None,
                )
                .on_field(&format!("{pf}.slug")));
            }
            if action.label.trim().is_empty() {
                return Err(LabError::invalid("action label cannot be empty", None)
                    .on_field(&format!("{pf}.label")));
            }
            validate_param_list(&action.params, &format!("{pf}.params"), false)?;

            let mut hook_count = 0usize;
            for (os, os_key, hook) in action.os.entries() {
                if let Some(hook) = hook {
                    hook_count += 1;
                    validate_hook(hook, os, None, &format!("{pf}.os.{os_key}"))?;
                }
            }
            if hook_count == 0 {
                return Err(LabError::invalid(
                    format!(
                        "action '{}' must define at least one OS script",
                        action.slug
                    ),
                    None,
                )
                .on_field(&format!("{pf}.os")));
            }
        }

        Ok(())
    }

    /// `true` when installing this pack requires binding at least one parameter in a profile.
    pub fn requires_profile(&self) -> bool {
        self.params
            .iter()
            .any(|p| p.required && p.default.is_none())
    }

    /// Return a member-safe copy of this manifest with all script bodies cleared.
    #[must_use]
    pub fn sanitized_for_member(&self) -> Self {
        let mut copy = self.clone();
        for spec in [
            &mut copy.os.windows,
            &mut copy.os.linux,
            &mut copy.os.mac_os,
        ]
        .into_iter()
        .flatten()
        {
            for hook in [
                &mut spec.install,
                &mut spec.health_check,
                &mut spec.pre_image_generalize,
                &mut spec.uninstall,
            ]
            .into_iter()
            .flatten()
            {
                hook.script.clear();
            }
            if let Some(logs) = &mut spec.logs
                && let Some(script) = &mut logs.script
            {
                script.script.clear();
            }
        }
        for action in &mut copy.actions {
            action.os.strip_scripts();
        }
        copy
    }
}

impl RunbookManifest {
    /// Parse a `.runbook.toml` string into a [`RunbookManifest`].
    pub fn from_toml(input: &str) -> LabResult<Self> {
        toml::from_str(input).map_err(|e| {
            LabError::invalid(
                format!("failed to parse runbook TOML manifest: {e}"),
                Some("Verify the runbook follows schema_version = 1 TOML syntax."),
            )
        })
    }

    /// Serialize this [`RunbookManifest`] into canonical pretty-printed TOML.
    pub fn to_toml(&self) -> LabResult<String> {
        toml::to_string_pretty(self).map_err(|e| {
            LabError::invalid(
                format!("failed to serialize runbook manifest to TOML: {e}"),
                None,
            )
        })
    }

    /// Perform strict structural and semantic validation on this runbook manifest.
    pub fn validate(&self) -> LabResult<()> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(LabError::invalid(
                format!(
                    "unsupported runbook schema_version {} (expected {MANIFEST_SCHEMA_VERSION})",
                    self.schema_version
                ),
                None,
            )
            .on_field("schema_version"));
        }
        validate_slug(&self.slug)?;
        if self.name.trim().is_empty() || self.name.len() > 128 {
            return Err(
                LabError::invalid("runbook name must be 1 to 128 characters", None)
                    .on_field("name"),
            );
        }
        if self.version.trim().is_empty() || self.version.len() > 64 {
            return Err(
                LabError::invalid("runbook version must be 1 to 64 characters", None)
                    .on_field("version"),
            );
        }
        if self.category.trim().is_empty() || self.category.len() > 64 {
            return Err(
                LabError::invalid("runbook category must be 1 to 64 characters", None)
                    .on_field("category"),
            );
        }

        validate_param_list(&self.params, "params", true)?;

        let mut hook_count = 0usize;
        for (os, os_key, hook) in self.os.entries() {
            if let Some(hook) = hook {
                hook_count += 1;
                validate_hook(hook, os, None, &format!("os.{os_key}"))?;
            }
        }
        if hook_count == 0 {
            return Err(
                LabError::invalid("runbook must define at least one OS script", None)
                    .on_field("os"),
            );
        }

        Ok(())
    }

    /// Return a member-safe copy of this runbook manifest with all script bodies cleared.
    #[must_use]
    pub fn sanitized_for_member(&self) -> Self {
        let mut copy = self.clone();
        copy.os.strip_scripts();
        copy
    }
}

/// Convert a validated JSON parameter or option value into its environment-variable string form.
pub fn json_value_to_env_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => {
            if *b {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_empty_json_value(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// Validate non-secret parameter values and secret parameter values against a [`ParamDef`] list.
///
/// When `target_os` is `Some(os)`, enforces `required` only for parameters applicable to `os`
/// (`os_only.is_empty() || os_only.contains(&os)`). When `target_os` is `None` (profile save),
/// checks all non-OS-restricted required parameters and validates every provided value's type,
/// enum membership, regex `pattern`, and `requires_param` dependency.
pub fn validate_bound_params(
    defs: &[ParamDef],
    params: &BTreeMap<String, serde_json::Value>,
    secrets_present: &BTreeSet<String>,
    new_secret_values: &BTreeMap<String, String>,
    target_os: Option<OsFamily>,
    require_all_required: bool,
) -> LabResult<()> {
    let by_key: HashMap<&str, &ParamDef> = defs.iter().map(|d| (d.key.as_str(), d)).collect();

    // Reject unknown keys in params or secrets.
    for key in params.keys() {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(LabError::invalid(
                format!("unknown parameter '{key}'"),
                Some("Remove the unknown parameter key or update the manifest."),
            )
            .on_field(&format!("params.{key}")));
        };
        if def.kind == ParamKind::Secret {
            return Err(LabError::invalid(
                format!("secret parameter '{key}' must be supplied under 'secrets', not 'params'"),
                None,
            )
            .on_field(&format!("params.{key}")));
        }
    }
    for (key, val) in new_secret_values {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(
                LabError::invalid(format!("unknown secret parameter '{key}'"), None)
                    .on_field(&format!("secrets.{key}")),
            );
        };
        if def.kind != ParamKind::Secret {
            return Err(LabError::invalid(
                format!("parameter '{key}' is not a secret; supply it under 'params'"),
                None,
            )
            .on_field(&format!("secrets.{key}")));
        }
        if let Some(pat) = def.pattern.as_deref() {
            let re = validate_regex(pat, &format!("secrets.{key}"))?;
            if !val.is_empty() && !re.is_match(val) {
                return Err(LabError::invalid(
                    format!("secret parameter '{key}' does not match required pattern"),
                    None,
                )
                .on_field(&format!("secrets.{key}")));
            }
        }
    }

    // Track which keys have a non-empty bound value (including defaults).
    let mut active_keys: BTreeSet<&str> = BTreeSet::new();
    for def in defs {
        if def.kind == ParamKind::Secret {
            if secrets_present.contains(&def.key)
                || new_secret_values
                    .get(&def.key)
                    .is_some_and(|v| !v.trim().is_empty())
            {
                active_keys.insert(def.key.as_str());
            }
            continue;
        }
        if let Some(val) = params.get(&def.key) {
            if !is_empty_json_value(val) {
                let re = def
                    .pattern
                    .as_deref()
                    .map(|p| validate_regex(p, &format!("params.{}", def.key)))
                    .transpose()?;
                validate_value_for_kind(
                    val,
                    def.kind,
                    &def.values,
                    re.as_ref(),
                    &format!("params.{}", def.key),
                )?;
                active_keys.insert(def.key.as_str());
            }
        } else if let Some(default_val) = &def.default
            && !is_empty_json_value(default_val)
        {
            active_keys.insert(def.key.as_str());
        }
    }

    for def in defs {
        let applies_to_os = match target_os {
            Some(os) => def.os_only.is_empty() || def.os_only.contains(&os),
            None => def.os_only.is_empty(),
        };
        if require_all_required
            && def.required
            && applies_to_os
            && !active_keys.contains(def.key.as_str())
        {
            let field = if def.kind == ParamKind::Secret {
                format!("secrets.{}", def.key)
            } else {
                format!("params.{}", def.key)
            };
            return Err(LabError::invalid(
                format!("required parameter '{}' is missing", def.key),
                Some("Provide a value for this required parameter."),
            )
            .on_field(&field));
        }
        if active_keys.contains(def.key.as_str())
            && let Some(req) = def.requires_param.as_deref()
            && !active_keys.contains(req)
        {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' requires parameter '{req}' to also be set",
                    def.key
                ),
                None,
            )
            .on_field(&format!("params.{}", def.key)));
        }
    }
    Ok(())
}

/// Validate install-time option values against [`InstallOptionDef`] for `os` and return the
/// resolved `(options_map, defer_start)` pair.
pub fn resolve_install_options(
    defs: &[InstallOptionDef],
    provided: &BTreeMap<String, serde_json::Value>,
    os: OsFamily,
) -> LabResult<(BTreeMap<String, serde_json::Value>, bool)> {
    let by_key: HashMap<&str, &InstallOptionDef> =
        defs.iter().map(|d| (d.key.as_str(), d)).collect();
    for key in provided.keys() {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(
                LabError::invalid(format!("unknown install option '{key}'"), None)
                    .on_field(&format!("options.{key}")),
            );
        };
        if !def.os_only.is_empty() && !def.os_only.contains(&os) {
            return Err(LabError::invalid(
                format!("install option '{key}' is not supported on {os:?}"),
                None,
            )
            .on_field(&format!("options.{key}")));
        }
    }

    let mut resolved = BTreeMap::new();
    let mut defer_start = false;
    for def in defs {
        if !def.os_only.is_empty() && !def.os_only.contains(&os) {
            continue;
        }
        let val = match provided.get(&def.key) {
            Some(v) => {
                validate_value_for_kind(
                    v,
                    def.kind,
                    &def.values,
                    None,
                    &format!("options.{}", def.key),
                )?;
                v.clone()
            }
            None => match &def.default {
                Some(d) => d.clone(),
                None => continue,
            },
        };
        if def.defer_start && val == serde_json::Value::Bool(true) {
            defer_start = true;
        }
        resolved.insert(def.key.clone(), val);
    }
    Ok((resolved, defer_start))
}

/// Validate per-OS profile overrides (`PackOsOverrides`).
pub fn validate_os_overrides(overrides: &PackOsOverrides) -> LabResult<()> {
    for (prefix, ov) in [
        ("os_overrides.windows", overrides.windows.as_ref()),
        ("os_overrides.linux", overrides.linux.as_ref()),
        ("os_overrides.mac_os", overrides.mac_os.as_ref()),
    ] {
        let Some(ov) = ov else { continue };
        if let Some(url) = ov.download_url.as_deref() {
            let trimmed = url.trim();
            if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
                return Err(LabError::invalid(
                    "download_url must start with 'https://' or 'http://'",
                    None,
                )
                .on_field(&format!("{prefix}.download_url")));
            }
        }
        if let Some(steps) = &ov.guided_steps {
            let spec = GuidedSpec {
                steps: steps.clone(),
            };
            validate_guided(
                &spec,
                ov.mode == Some(PackMode::Guided),
                &format!("{prefix}.guided_steps"),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE_PACK_TOML: &str =
        include_str!("../../../docs/examples/endpoint-agent.pack.toml");

    #[test]
    fn reference_endpoint_agent_pack_parses_validates_and_roundtrips() {
        let manifest = PackManifest::from_toml(REFERENCE_PACK_TOML)
            .expect("reference Acme Endpoint Agent pack TOML should parse");
        manifest
            .validate()
            .expect("reference Acme Endpoint Agent pack should pass validation");

        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.slug, "endpoint-agent");
        assert_eq!(manifest.name, "Acme Endpoint Agent");
        assert_eq!(manifest.version, "1.0.0");
        assert_eq!(manifest.category, "endpoint-agent");
        assert!(manifest.health.on_revert);
        assert!(!manifest.health.on_boot);
        assert!(manifest.requires_profile());

        // Parameters: tenant, reg_code, device_group, proxy, proxy_test_ip
        assert_eq!(manifest.params.len(), 5);
        assert_eq!(manifest.params[0].key, "tenant");
        assert!(manifest.params[0].required);
        assert!(manifest.params[0].effective_scrub());
        assert!(!manifest.params[0].member_visible);

        assert_eq!(manifest.params[1].key, "reg_code");
        assert_eq!(manifest.params[1].kind, ParamKind::Secret);
        assert!(manifest.params[1].effective_scrub());

        assert_eq!(manifest.params[4].key, "proxy_test_ip");
        assert_eq!(manifest.params[4].os_only, vec![OsFamily::Linux]);
        assert_eq!(manifest.params[4].requires_param.as_deref(), Some("proxy"));

        // Install options: start_on_first_boot (Windows, defer_start = true)
        assert_eq!(manifest.install_options.len(), 1);
        let opt = &manifest.install_options[0];
        assert_eq!(opt.key, "start_on_first_boot");
        assert_eq!(opt.kind, ParamKind::Bool);
        assert_eq!(opt.default, Some(serde_json::Value::Bool(false)));
        assert_eq!(opt.os_only, vec![OsFamily::Windows]);
        assert!(opt.defer_start);

        // Supported OSes
        assert_eq!(
            manifest.os.supported_os(),
            vec![OsFamily::Windows, OsFamily::Linux, OsFamily::MacOs]
        );

        // Windows spec
        let win = manifest.os.get(OsFamily::Windows).unwrap();
        assert_eq!(win.mode, PackMode::Automatic);
        assert_eq!(win.shell, Some(PackShell::Powershell));
        let win_art = win.artifact.as_ref().unwrap();
        assert_eq!(win_art.default_source, ArtifactSource::Download);
        assert_eq!(win_art.magic_check, MagicCheck::Msi);
        assert_eq!(win_art.cache_ttl_hours, 24);
        assert!(win.install.as_ref().unwrap().needs_artifact);
        assert!(win.health_check.is_some());
        assert!(win.uninstall.is_some());
        assert_eq!(win.guided.as_ref().unwrap().steps.len(), 3);
        let win_logs = win.logs.as_ref().unwrap();
        assert_eq!(win_logs.paths.len(), 3);
        assert!(
            win_logs
                .native
                .as_ref()
                .and_then(|n| n.windows_event_log.as_ref())
                .is_some()
        );

        // Linux spec + pre_image_generalize + journald
        let linux = manifest.os.get(OsFamily::Linux).unwrap();
        assert_eq!(linux.mode, PackMode::Automatic);
        assert_eq!(linux.shell, Some(PackShell::Sh));
        assert_eq!(
            linux.artifact.as_ref().unwrap().magic_check,
            MagicCheck::ElfOrScript
        );
        assert!(linux.pre_image_generalize.is_some());
        let linux_logs = linux.logs.as_ref().unwrap();
        assert_eq!(linux_logs.paths.len(), 3);
        assert!(
            linux_logs
                .native
                .as_ref()
                .and_then(|n| n.journald.as_ref())
                .is_some()
        );

        // macOS spec + unified log
        let mac = manifest.os.get(OsFamily::MacOs).unwrap();
        assert_eq!(mac.mode, PackMode::Automatic);
        assert_eq!(mac.shell, Some(PackShell::Sh));
        assert_eq!(
            mac.artifact.as_ref().unwrap().magic_check,
            MagicCheck::PkgXar
        );
        let mac_logs = mac.logs.as_ref().unwrap();
        assert_eq!(mac_logs.paths.len(), 5);
        assert!(
            mac_logs
                .native
                .as_ref()
                .and_then(|n| n.macos_unified_log.as_ref())
                .is_some()
        );

        // Day-2 actions
        assert_eq!(manifest.actions.len(), 2);
        assert_eq!(manifest.actions[0].slug, "restart");
        assert!(manifest.actions[0].recheck_health);
        assert_eq!(manifest.actions[0].os.supported_os().len(), 3);
        assert_eq!(manifest.actions[1].slug, "toggle-debug-logging");
        assert_eq!(manifest.actions[1].params.len(), 1);
        assert_eq!(manifest.actions[1].params[0].kind, ParamKind::Enum);
        assert_eq!(
            manifest.actions[1].params[0].values,
            vec!["info".to_owned(), "debug".to_owned()]
        );

        // TOML roundtrip preserves the full manifest cleanly.
        let serialized = manifest.to_toml().expect("to_toml should succeed");
        let reparsed = PackManifest::from_toml(&serialized).expect("reparse should succeed");
        reparsed.validate().expect("reparsed should validate");
        assert_eq!(reparsed, manifest);

        // Member sanitization clears all script bodies.
        let sanitized = manifest.sanitized_for_member();
        assert!(
            sanitized
                .os
                .windows
                .as_ref()
                .unwrap()
                .install
                .as_ref()
                .unwrap()
                .script
                .is_empty()
        );
        assert!(
            sanitized
                .os
                .linux
                .as_ref()
                .unwrap()
                .pre_image_generalize
                .as_ref()
                .unwrap()
                .script
                .is_empty()
        );
        assert!(
            sanitized.actions[0]
                .os
                .linux
                .as_ref()
                .unwrap()
                .script
                .is_empty()
        );
    }

    #[test]
    fn slug_and_param_key_validation() {
        assert!(validate_slug("a").is_ok());
        assert!(validate_slug("agent-v2-0").is_ok());
        assert!(validate_slug(&"a".repeat(MAX_SLUG_LEN)).is_ok());
        assert!(validate_slug("").is_err());
        assert!(validate_slug("-leading").is_err());
        assert!(validate_slug("UpperCase").is_err());
        assert!(validate_slug("has_underscore").is_err());
        assert!(validate_slug(&"a".repeat(MAX_SLUG_LEN + 1)).is_err());

        assert!(validate_param_key("a").is_ok());
        assert!(validate_param_key("api_key_2").is_ok());
        assert!(validate_param_key(&"a".repeat(MAX_PARAM_KEY_LEN)).is_ok());
        assert!(validate_param_key("").is_err());
        assert!(validate_param_key("1digit_first").is_err());
        assert!(validate_param_key("_leading").is_err());
        assert!(validate_param_key("has-hyphen").is_err());
        assert!(validate_param_key("CamelCase").is_err());
        assert!(validate_param_key(&"a".repeat(MAX_PARAM_KEY_LEN + 1)).is_err());
    }

    #[test]
    fn pack_manifest_validation_rejects_bad_inputs() {
        let base_toml = r#"
schema_version = 1
slug = "sysmon"
name = "Sysmon"

[os.windows]
mode = "automatic"
shell = "powershell"

[os.windows.install]
script = "Write-Output 'ok'"
"#;
        let base = PackManifest::from_toml(base_toml).unwrap();
        assert!(base.validate().is_ok());
        assert!(!base.requires_profile());

        // Unsupported schema_version
        let mut bad = base.clone();
        bad.schema_version = 2;
        assert_eq!(bad.validate().unwrap_err().field(), Some("schema_version"));

        // Secret with default value or member_visible
        let mut bad = base.clone();
        bad.params.push(ParamDef {
            key: "api_key".into(),
            label: "API key".into(),
            kind: ParamKind::Secret,
            required: true,
            scrub: true,
            member_visible: false,
            default: Some(serde_json::json!("leaked")),
            values: vec![],
            pattern: None,
            os_only: vec![],
            requires_param: None,
            help_md: None,
        });
        assert!(bad.validate().is_err());

        bad.params[0].default = None;
        bad.params[0].member_visible = true;
        assert!(bad.validate().is_err());

        // Invalid regex pattern
        let mut bad = base.clone();
        bad.params.push(ParamDef {
            key: "host".into(),
            label: "Host".into(),
            kind: ParamKind::String,
            required: false,
            scrub: false,
            member_visible: false,
            default: None,
            values: vec![],
            pattern: Some("[unclosed".into()),
            os_only: vec![],
            requires_param: None,
            help_md: None,
        });
        assert!(bad.validate().is_err());

        // Incompatible shell for OS
        let mut bad = base.clone();
        bad.os.windows.as_mut().unwrap().shell = Some(PackShell::Sh);
        assert!(bad.validate().is_err());

        // Action with secret parameter is rejected
        let mut bad = base.clone();
        bad.actions.push(PackActionDef {
            slug: "rotate".into(),
            label: "Rotate".into(),
            description: String::new(),
            confirm: false,
            requires_installed: true,
            recheck_health: false,
            params: vec![ParamDef {
                key: "token".into(),
                label: "Token".into(),
                kind: ParamKind::Secret,
                required: true,
                scrub: true,
                member_visible: false,
                default: None,
                values: vec![],
                pattern: None,
                os_only: vec![],
                requires_param: None,
                help_md: None,
            }],
            os: OsHookSpecs {
                windows: Some(PackHookSpec {
                    shell: Some(PackShell::Powershell),
                    timeout_secs: Some(60),
                    post_check_wait_secs: None,
                    needs_artifact: false,
                    script: "Write-Output 'ok'".into(),
                }),
                linux: None,
                mac_os: None,
            },
        });
        assert!(bad.validate().is_err());

        // Cross-OS native log collector rejected
        let mut bad = base;
        bad.os.windows.as_mut().unwrap().logs = Some(LogCollectorSpec {
            paths: vec![],
            native: Some(NativeLogCollector {
                windows_event_log: None,
                journald: Some(JournaldLogSpec {
                    unit_patterns: vec!["*test*".into()],
                    max_lines_per_unit: 1000,
                }),
                macos_unified_log: None,
            }),
            script: None,
        });
        assert!(bad.validate().is_err());
    }

    #[test]
    fn runbook_manifest_parses_validates_and_roundtrips() {
        let toml_src = r#"
schema_version = 1
slug = "net-diag"
name = "Network Diagnostics"
category = "diagnostics"
description = "Capture routing and DNS diagnostics."
safety_snapshot = true
confirm = false
collect_bundle = true

[[params]]
key = "target_host"
label = "Target host"
kind = "string"
required = true
default = "example.com"
pattern = "^[a-zA-Z0-9.-]+$"

[[params]]
key = "probe_token"
label = "Probe token"
kind = "secret"
required = false

[os.linux]
shell = "sh"
timeout_secs = 120
script = '''
set -eu
ip route > "$LAB_BUNDLE_DIR/routes.txt"
printf '{"ok":true}\n' > "$LAB_RESULT_FILE"
'''
"#;
        let runbook = RunbookManifest::from_toml(toml_src).unwrap();
        runbook.validate().unwrap();
        assert!(runbook.safety_snapshot);
        assert!(runbook.collect_bundle);
        assert_eq!(runbook.os.supported_os(), vec![OsFamily::Linux]);

        let roundtrip = RunbookManifest::from_toml(&runbook.to_toml().unwrap()).unwrap();
        assert_eq!(roundtrip, runbook);

        let sanitized = runbook.sanitized_for_member();
        assert!(sanitized.os.linux.as_ref().unwrap().script.is_empty());
    }

    #[test]
    fn structured_health_result_enforces_caps() {
        let ok_json = r#"{
            "state": "installed",
            "healthy": true,
            "version": "1.2.3",
            "summary": "Service is running.",
            "deferred_cleared": true,
            "checks": [
                { "name": "Service", "status": "ok", "detail": "Running" }
            ]
        }"#;
        let parsed = StructuredHealthResult::from_json_bounded(ok_json).unwrap();
        assert_eq!(parsed.state, HealthState::Installed);
        assert!(parsed.healthy);
        assert!(parsed.deferred_cleared);
        assert_eq!(parsed.checks.len(), 1);

        // Exceeds 32 checks cap
        let too_many = StructuredHealthResult {
            state: HealthState::Installed,
            healthy: true,
            version: None,
            summary: None,
            deferred_cleared: false,
            details: None,
            checks: (0..=MAX_HEALTH_CHECKS)
                .map(|i| HealthCheckItem {
                    name: format!("check-{i}"),
                    status: HealthCheckStatus::Ok,
                    detail: None,
                })
                .collect(),
        };
        assert_eq!(too_many.validate().unwrap_err().field(), Some("checks"));

        // Exceeds 64 KiB JSON cap
        let oversized = StructuredHealthResult {
            state: HealthState::Installed,
            healthy: true,
            version: None,
            summary: Some("x".repeat(MAX_HEALTH_JSON_BYTES + 1)),
            deferred_cleared: false,
            details: None,
            checks: vec![],
        };
        assert!(oversized.validate().is_err());

        let raw_oversized = format!(
            "{{\"state\":\"installed\",\"healthy\":true,\"summary\":\"{}\"}}",
            "a".repeat(MAX_HEALTH_JSON_BYTES)
        );
        assert!(StructuredHealthResult::from_json_bounded(&raw_oversized).is_err());
    }
}
