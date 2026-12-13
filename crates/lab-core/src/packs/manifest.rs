//! TOML v1 manifest schemas ([`PackManifest`], [`RunbookManifest`]), core enums, and
//! [`StructuredHealthResult`] contracts.

use crate::{LabError, LabResult, OsFamily};

#[cfg(doc)]
use super::PackProfile;
use super::{
    DEFAULT_CACHE_TTL_HOURS, DEFAULT_JOURNALD_MAX_LINES, DEFAULT_MACOS_UNIFIED_LOG_MAX_BYTES,
    DEFAULT_PACK_ARTIFACT_MAX_BYTES, DEFAULT_WINDOWS_EVENT_LOG_MAX_EVENTS, MAX_HEALTH_CHECKS,
    MAX_HEALTH_JSON_BYTES,
};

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
    /// Ownership scope for a software pack, pack profile, or runbook script.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ResourceScope {
        /// Shared cluster-level catalog resource managed by admins and operators.
        #[default]
        Global,
        /// Personal resource owned by an individual user (optionally shared with others).
        User,
    }

    /// Audience visibility for a software pack, pack profile, or runbook script.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ResourceVisibility {
        /// Visible and usable only by its owner (and admins, plus operators for global items).
        Private,
        /// Shared with selected roles, groups, and/or individual users.
        Scoped,
        /// Visible and usable by every signed-in user (viewers remain read-only).
        #[default]
        Everyone,
    }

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
        #[serde(default = "crate::default_true")]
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
        /// Whether this `kind = "secret"` parameter may be injected into a running guest via
        /// `POST /api/machines/{id}/type-secret` (deny-by-default: `false`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub allow_type_secret: bool,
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
        #[serde(default = "crate::default_true")]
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
        #[serde(default = "crate::default_true")]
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
        /// Optional compute node placement labels required by machines installing this pack.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub required_node_labels: Vec<String>,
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

    pub(super) fn entries(&self) -> [(OsFamily, &'static str, Option<&OsPackSpec>); 3] {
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

    pub(super) fn entries(&self) -> [(OsFamily, &'static str, Option<&PackHookSpec>); 3] {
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

impl ResourceScope {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::User => "user",
        }
    }
}

impl std::fmt::Display for ResourceScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ResourceScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "global" => Ok(Self::Global),
            "user" => Ok(Self::User),
            other => Err(format!(
                "unknown resource scope '{other}' (expected global or user)"
            )),
        }
    }
}

impl ResourceVisibility {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Scoped => "scoped",
            Self::Everyone => "everyone",
        }
    }
}

impl std::fmt::Display for ResourceVisibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ResourceVisibility {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "private" => Ok(Self::Private),
            "scoped" => Ok(Self::Scoped),
            "everyone" => Ok(Self::Everyone),
            other => Err(format!(
                "unknown resource visibility '{other}' (expected private, scoped, or everyone)"
            )),
        }
    }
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

    /// Return a member-safe copy of this runbook manifest with all script bodies cleared.
    #[must_use]
    pub fn sanitized_for_member(&self) -> Self {
        let mut copy = self.clone();
        copy.os.strip_scripts();
        copy
    }
}
