// Pure Markdown prompt builders for AI coding agents authoring Testlab Software Packs
// (`.pack.toml`) and standalone Runbook Scripts (`.runbook.toml`).
// Every field, type, constraint, default, and env var mirrors `crates/lab-core/src/packs/`.

export interface PackAgentPromptOptions {
	/** Optional existing `.pack.toml` content so the agent can edit or extend it. */
	currentToml?: string;
	/** Optional human-readable name of the current pack. */
	packName?: string;
	/** Optional slug of the current pack. */
	packSlug?: string;
}

export interface RunbookAgentPromptOptions {
	/** Optional existing `.runbook.toml` content so the agent can edit or extend it. */
	currentToml?: string;
	/** Optional human-readable name of the current runbook. */
	runbookName?: string;
	/** Optional slug of the current runbook. */
	runbookSlug?: string;
}

/**
 * Wrap `content` in a Markdown fenced code block whose backtick fence is guaranteed
 * to be longer than any backtick run inside `content`.
 */
export function markdownFence(content: string, language: string): string {
	let longest = 0;
	for (const match of content.matchAll(/`+/g)) {
		if (match[0].length > longest) longest = match[0].length;
	}
	const fence = '`'.repeat(Math.max(3, longest + 1));
	const body = content.replace(/\r\n/g, '\n').replace(/\n+$/, '');
	return `${fence}${language}\n${body}\n${fence}`;
}

/** Minimal valid `.pack.toml` example exercising automatic install, params, options, health check, logs, and a Day-2 action. */
export const MINIMAL_PACK_TOML_EXAMPLE = `schema_version = 1
slug = "example-agent"
name = "Example Agent"
version = "1.0.0"
category = "endpoint-agent"
description = "Cross-platform example agent pack."

[health]
on_revert = true
on_boot = false

[[params]]
key = "tenant"
label = "Tenant"
kind = "string"
required = true
scrub = true
member_visible = false
pattern = "^[^\\\\s\\"'\\x60]+$"
help_md = "Tenant identifier for enrollment."

[[params]]
key = "reg_token"
label = "Registration token"
kind = "secret"
required = true
scrub = true
member_visible = false
help_md = "Sealed in a Pack Profile; never stored in TOML."

[[install_options]]
key = "start_on_first_boot"
label = "Start on first boot"
kind = "bool"
default = false
os_only = ["windows"]
defer_start = true
help_md = "Defer service start until next boot when preparing base images."

[os.linux]
mode = "automatic"
shell = "bash"

[os.linux.artifact]
default_source = "download"
default_url = "https://downloads.example.test/example-agent-install.sh"
fallback_filename = "example-agent-install.sh"
cache_ttl_hours = 24
magic_check = "elf_or_script"
max_bytes = 536870912
guest_cleanup = true

[os.linux.install]
timeout_secs = 1200
post_check_wait_secs = 90
needs_artifact = true
script = '''
set -euo pipefail
/bin/bash "$LAB_ARTIFACT" --tenant "$LAB_PARAM_TENANT" --token "$LAB_PARAM_REG_TOKEN"
'''

[os.linux.health_check]
timeout_secs = 60
script = '''
set -euo pipefail
if ! systemctl list-unit-files example-agent.service >/dev/null 2>&1; then
  printf '{"state":"not_installed","healthy":false,"summary":"Not installed."}\\n' > "$LAB_RESULT_FILE"
  exit 3
fi
if systemctl is-active --quiet example-agent.service; then
  printf '{"state":"installed","healthy":true,"summary":"Service is running.","deferred_cleared":true,"checks":[{"name":"Service: example-agent","status":"ok","detail":"Running"}]}\\n' > "$LAB_RESULT_FILE"
  exit 0
fi
printf '{"state":"installed","healthy":false,"summary":"Service is stopped.","checks":[{"name":"Service: example-agent","status":"warn","detail":"Stopped"}]}\\n' > "$LAB_RESULT_FILE"
exit 1
'''

[os.linux.uninstall]
timeout_secs = 600
script = '''
set -euo pipefail
systemctl disable --now example-agent.service 2>/dev/null || true
rm -rf /opt/example-agent /etc/example-agent
'''

[[os.linux.logs.paths]]
root = "/var/log/example-agent"
extensions = [".log", ".txt", ".json"]
include_rotated = true
max_depth = 4

[os.linux.logs.native.journald]
unit_patterns = ["*example-agent*"]
max_lines_per_unit = 50000

[[actions]]
slug = "restart"
label = "Restart service"
description = "Restart the agent service and recheck health."
confirm = false
requires_installed = true
recheck_health = true

[actions.os.linux]
shell = "bash"
timeout_secs = 120
script = '''
set -euo pipefail
systemctl restart example-agent.service
'''`;

/** Minimal valid `.runbook.toml` example exercising params, bundle capture, and structured result JSON. */
export const MINIMAL_RUNBOOK_TOML_EXAMPLE = `schema_version = 1
slug = "net-diagnostics"
name = "Network diagnostics"
version = "1.0.0"
category = "diagnostics"
description = "Capture routing table and DNS health into a scrubbed bundle."
safety_snapshot = false
confirm = false
collect_bundle = true

[[params]]
key = "target_host"
label = "Target host"
kind = "string"
required = true
default = "1.1.1.1"
pattern = "^[A-Za-z0-9._-]+$"
help_md = "Hostname or IP address to probe."

[os.linux]
shell = "bash"
timeout_secs = 180
script = '''
set -euo pipefail
ip addr > "$LAB_BUNDLE_DIR/ip-addr.txt"
ip route > "$LAB_BUNDLE_DIR/ip-route.txt"
ping -c 3 "$LAB_PARAM_TARGET_HOST" > "$LAB_BUNDLE_DIR/ping.txt" 2>&1 || true
printf '{"target":"%s","bundle_written":true}\\n' "$LAB_PARAM_TARGET_HOST" > "$LAB_RESULT_FILE"
'''

[os.windows]
shell = "powershell"
timeout_secs = 180
script = '''
$ErrorActionPreference = 'Stop'
ipconfig /all | Out-File -FilePath (Join-Path $env:LAB_BUNDLE_DIR 'ipconfig.txt') -Encoding UTF8
$ok = Test-Connection -ComputerName $env:LAB_PARAM_TARGET_HOST -Count 2 -Quiet
[PSCustomObject]@{ target = $env:LAB_PARAM_TARGET_HOST; reachable = $ok } |
  ConvertTo-Json -Compress | Set-Content -Path $env:LAB_RESULT_FILE -Encoding UTF8
'''`;

/**
 * Build a complete, schema-accurate Markdown brief for an AI coding agent to author
 * or update a Testlab Software Pack (`.pack.toml`, `schema_version = 1`).
 */
export function buildPackAgentPrompt(options: PackAgentPromptOptions = {}): string {
	const currentToml = options.currentToml?.trim() ?? '';
	const hasCurrent = currentToml.length > 0;
	const subjectLabel = options.packName?.trim()
		? `“${options.packName.trim()}”${options.packSlug?.trim() ? ` (\`${options.packSlug.trim()}\`)` : ''}`
		: options.packSlug?.trim()
			? `\`${options.packSlug.trim()}\``
			: 'the existing pack below';

	const sections: string[] = [
		'# Testlab Software Pack (`.pack.toml`) Authoring Guide',
		'',
		hasCurrent
			? `Update or extend the Testlab Software Pack manifest for ${subjectLabel}. Output a single complete, valid \`.pack.toml\` (\`schema_version = 1\`) ready to paste into **Admin → Software → TOML** or import via **Import TOML**.`
			: 'Author a Testlab Software Pack manifest as a single complete, valid `.pack.toml` (`schema_version = 1`) ready to import in **Admin → Software → Import TOML**.',
		'',
		'## Strict rules',
		'',
		'- **No unknown keys:** every TOML table uses strict validation (`deny_unknown_fields`). Only emit fields documented below.',
		'- **Zero secrets in TOML:** never hardcode passwords, tokens, or API keys. Declare `kind = "secret"` under `[[params]]` with no `default`; admins seal secret values separately in a Pack Profile.',
		"- **TOML literal strings for scripts:** wrap multiline shell/PowerShell scripts in single-quoted literal blocks (`'''...'''`) so backslashes and double quotes are not mangled.",
		'- **Safe script hygiene:** read inputs from environment variables (`$LAB_PARAM_*` / `$env:LAB_PARAM_*`), never echo secrets to stdout/stderr, and fail cleanly on non-zero exit codes.',
		'',
		'## Top-level fields & `[health]`',
		'',
		'| Field | Type | Rules & defaults |',
		'|---|---|---|',
		'| `schema_version` | integer | Required. Must be `1`. |',
		'| `slug` | string | Required. `^[a-z0-9][a-z0-9-]{0,47}$` (1–48 chars). |',
		'| `name` | string | Required. 1–128 chars. |',
		'| `version` | string | 1–64 chars (default `"1.0.0"`). |',
		'| `category` | string | 1–64 chars (default `"general"`, e.g. `"endpoint-agent"`, `"diagnostics"`). |',
		'| `description` | string | Optional short description. |',
		'| `[health].on_revert` | bool | Recheck health after reverting a running snapshot (default `true`). |',
		'| `[health].on_boot` | bool | Recheck health after machine boot (default `false`). |',
		'',
		'## Parameters (`[[params]]`)',
		'',
		'Bound in Pack Profiles (or defaulted for stateless packs) and exported as `LAB_PARAM_<UPPERCASE_KEY>`.',
		'',
		'| Field | Type | Rules & defaults |',
		'|---|---|---|',
		'| `key` | string | Required. Unique `^[a-z][a-z0-9_]{0,47}$` (1–48 chars). |',
		'| `label` | string | Required. Non-empty UI/CLI label. |',
		'| `kind` | string | `"string"` (default), `"secret"`, `"bool"`, `"int"`, or `"enum"`. |',
		'| `required` | bool | Default `false`. |',
		'| `scrub` | bool | Redact value from logs, errors, health JSON, and bundles (always `true` for `"secret"`). |',
		'| `member_visible` | bool | Default `false`. Must be `false` for `"secret"`. |',
		'| `allow_type_secret` | bool | Default `false`. Only valid for `kind = "secret"`; allows keyboard injection into a guest. |',
		'| `default` | typed | Optional default matching `kind`. **Forbidden** for `kind = "secret"`. |',
		'| `values` | string[] | Required non-empty unique strings for `kind = "enum"`; forbidden otherwise. |',
		'| `pattern` | string | Optional Rust regex (1–1,024 bytes) validated on `string`/`secret` values and defaults. |',
		'| `os_only` | string[] | Optional subset of `["windows", "linux", "mac_os"]` (empty = all OSes). |',
		'| `requires_param` | string | Optional key of another param in the same list (must exist, no self/cycles). |',
		'| `help_md` | string | Optional Markdown guidance shown beside the input. |',
		'',
		'## Install options (`[[install_options]]`)',
		'',
		'Per-install toggles/choices exported to `install` as `LAB_OPT_<UPPERCASE_KEY>`.',
		'',
		'- `key` (`^[a-z][a-z0-9_]{0,47}$`, unique), `label` (non-empty).',
		'- `kind`: **must be `"bool"` or `"enum"`** (never `"string"`, `"int"`, or `"secret"`).',
		'- `default`: optional boolean or enum string.',
		'- `values`: required non-empty unique strings when `kind = "enum"`; forbidden for `"bool"`.',
		'- `os_only`: optional subset of `["windows", "linux", "mac_os"]` (TOML alias `os` also accepted).',
		'- `defer_start`: boolean (default `false`); **only valid when `kind = "bool"`**. When enabled at install time, a stopped service reports as waiting for next boot until reboot or `deferred_cleared = true`.',
		'- `help_md`: optional Markdown help.',
		'',
		'## Per-OS sections (`[os.windows]`, `[os.linux]`, `[os.mac_os]`)',
		'',
		'Configure only the OS families this pack supports (or set `mode = "off"`).',
		'',
		'- `mode`: `"automatic"` (unattended guest scripts; requires `[os.<family>.install]`), `"guided"` (Markdown checklist; requires `[os.<family>.guided].steps`), or `"off"` (default).',
		'- `shell`: default interpreter inherited by hooks under this OS:',
		'  - `windows`: `"powershell"` or `"pwsh"`',
		'  - `linux` / `mac_os`: `"sh"`, `"bash"`, or `"pwsh"`',
		'',
		'### Artifact (`[os.<family>.artifact]`)',
		'',
		'Required (`default_source = "download"` or `"upload"`) whenever `install.needs_artifact = true`.',
		'',
		'- `default_source`: `"none"` (default), `"download"`, or `"upload"`.',
		'- `default_url`: `https://` URL when `default_source = "download"` (no `http://`, no whitespace, no `user@host`).',
		'- `fallback_filename`: plain filename without `/`, `\\`, `:`, or `..`.',
		'- `cache_ttl_hours`: download cache refresh interval in hours (default `24`).',
		'- `magic_check`: `"auto"` (default), `"msi"`, `"pkg_xar"`, `"elf_or_script"`, `"zip"`, `"tar_gz"`, `"any_non_html"`, or `"none"`. Every mode except `"none"` rejects HTML error pages.',
		'- `max_bytes`: 1 to `2147483648` (2 GiB; default `536870912` = 512 MiB).',
		'- `sha256_pin`: optional 64-char hex SHA-256 checksum.',
		'- `guest_cleanup`: remove staged artifact after hook exits (default `true`).',
		'',
		'### Lifecycle hooks',
		'',
		'Tables under `[os.<family>.*]`: `install`, `health_check`, `uninstall`, `pre_image_generalize`.',
		'',
		'- `script` (required, non-empty): script body executed inside the guest.',
		'- `shell` (optional): OS-compatible shell override (required if `[os.<family>].shell` is omitted).',
		'- `timeout_secs` (optional): `1`–`7200` (defaults: `install` `1200`, `uninstall` `600`, `health_check` `60`, `pre_image_generalize` `120`).',
		'- `post_check_wait_secs` (optional, `install` only): `0`–`1800` (default `90`) settling window for post-install health checks.',
		'- `needs_artifact` (optional bool, default `false`): stage the OS artifact at `$LAB_ARTIFACT` before running.',
		'',
		'### Health check contract (two-tier)',
		'',
		'1. **Tier 1 exit codes:** `0` = installed & healthy, `1` = installed & unhealthy, `2` = degraded, `3` = not installed.',
		'2. **Tier 2 JSON (`$LAB_RESULT_FILE`, preferred; <= 64 KiB, <= 32 `checks`):**',
		markdownFence(
			JSON.stringify(
				{
					state: 'installed',
					healthy: true,
					version: '1.2.3',
					summary: 'Service is running.',
					deferred_cleared: true,
					checks: [{ name: 'Service: example-agent', status: 'ok', detail: 'Running' }]
				},
				null,
				2
			),
			'json'
		),
		'- `state`: `"not_installed"` | `"installing"` | `"installed"` | `"degraded"` | `"failed"`',
		'- `checks[].status`: `"ok"` | `"warn"` | `"error"` | `"info"`',
		'',
		'### Hybrid 3-layer log collection (`[os.<family>.logs]`)',
		'',
		'`$LAB_LOG_DIR` is always collected automatically alongside these rules, and all outputs are scrubbed in UTF-8 and UTF-16LE.',
		'',
		'- **Layer 1 — Filesystem rules (`[[os.<family>.logs.paths]]`):** `root` (required), `extensions` (e.g. `[".log", ".txt"]`; empty = all), `include_rotated` (bool), `max_depth` (`1`–`64`), `path_regex` (optional Rust regex).',
		'- **Layer 2 — OS-native logs (must match the OS table):**',
		'  - `[os.windows.logs.native.windows_event_log]`: at least one of `providers`, `log_name_globs`, or `msi_match_regex`; optional `output_file` (relative zip path, no `..` or `:`) and `max_events_per_source` (`1`–`100000`, default `2500`).',
		'  - `[os.linux.logs.native.journald]`: `unit_patterns` (non-empty glob list), `max_lines_per_unit` (`1`–`500000`, default `50000`).',
		'  - `[os.mac_os.logs.native.macos_unified_log]`: `predicate` (required), optional `output_file`, `last` (`<int>[s|m|h|d]`, default `"24h"`), `max_bytes` (`1`–`268435456`, default `20971520`).',
		'- **Layer 3 — Custom collector (`[os.<family>.logs.script]`):** hook writing extra files into `$LAB_BUNDLE_DIR/custom/`.',
		'',
		'### Guided checklist (`[os.<family>.guided]`)',
		'',
		'- `steps = ["Step 1 in Markdown", ...]` — 1–50 non-empty Markdown strings (<= 4,000 chars each). Required when `mode = "guided"`.',
		'',
		'## Day-2 custom actions (`[[actions]]`)',
		'',
		'- `slug` (`^[a-z0-9][a-z0-9-]{0,47}$`, unique within pack), `label` (non-empty), `description` (optional).',
		'- `confirm` (default `false`), `requires_installed` (default `true`), `recheck_health` (default `false`).',
		'- `[[actions.params]]`: optional invocation-time parameters (**`kind = "secret"` is forbidden** on actions).',
		'- `[actions.os.windows]`, `[actions.os.linux]`, `[actions.os.mac_os]`: at least one OS required; **every action hook must specify `shell` explicitly** (default timeout `300`s).',
		'',
		'## Runtime environment variables',
		'',
		'Use `$env:VAR` in PowerShell / `pwsh` and `"$VAR"` in `sh` / `bash`.',
		'',
		'- `LAB_PARAM_<UPPER_KEY>`: resolved parameter value (booleans as `"true"` / `"false"`, ints as decimal strings).',
		'- `LAB_OPT_<UPPER_KEY>`: resolved install option value (`install` hook).',
		'- `LAB_ARTIFACT`: staged installer path when `needs_artifact = true`.',
		'- `LAB_LOG_DIR`: persistent per-pack log directory inside the guest (stdout/stderr also teed to `<hook>-output.log`).',
		'- `LAB_RESULT_FILE`: file path for structured JSON output (`health_check`, `pre_image_generalize`).',
		'- `LAB_BUNDLE_DIR`: directory for collected files (`logs.script` writes to `$LAB_BUNDLE_DIR/custom/`).',
		'- `LAB_PARAMS_JSON`: path to `0600` JSON file containing resolved parameters.',
		'',
		'## Minimal valid `.pack.toml` example',
		'',
		markdownFence(MINIMAL_PACK_TOML_EXAMPLE, 'toml')
	];

	if (hasCurrent) {
		sections.push('', '## Current pack manifest to update', '', markdownFence(currentToml, 'toml'));
	}

	return `${sections.join('\n')}\n`;
}

/**
 * Build a concise, schema-accurate Markdown brief for an AI coding agent to author
 * or update a Testlab Runbook Script (`.runbook.toml`, `schema_version = 1`).
 */
export function buildRunbookAgentPrompt(options: RunbookAgentPromptOptions = {}): string {
	const currentToml = options.currentToml?.trim() ?? '';
	const hasCurrent = currentToml.length > 0;
	const subjectLabel = options.runbookName?.trim()
		? `“${options.runbookName.trim()}”${options.runbookSlug?.trim() ? ` (\`${options.runbookSlug.trim()}\`)` : ''}`
		: options.runbookSlug?.trim()
			? `\`${options.runbookSlug.trim()}\``
			: 'the existing runbook below';

	const sections: string[] = [
		'# Testlab Runbook Script (`.runbook.toml`) Authoring Guide',
		'',
		hasCurrent
			? `Update or extend the Testlab Runbook manifest for ${subjectLabel}. Output a single complete, valid \`.runbook.toml\` (\`schema_version = 1\`) ready to paste into **Admin → Software → Runbooks → TOML** or import via **Import TOML**.`
			: 'Author a Testlab Runbook Script manifest as a single complete, valid `.runbook.toml` (`schema_version = 1`) ready to import in **Admin → Software → Runbooks → Import TOML**.',
		'',
		'## Strict rules',
		'',
		'- **No unknown keys:** every TOML table enforces `deny_unknown_fields`.',
		'- **Zero secrets in TOML:** declare `kind = "secret"` under `[[params]]` with no `default`; admins seal secret values separately on the runbook.',
		"- **Explicit shell per OS:** every `[os.<family>]` hook must declare `shell` explicitly and define a non-empty `script` (prefer `'''...'''` literal strings).",
		'',
		'## Top-level fields',
		'',
		'| Field | Type | Rules & defaults |',
		'|---|---|---|',
		'| `schema_version` | integer | Required. Must be `1`. |',
		'| `slug` | string | Required. `^[a-z0-9][a-z0-9-]{0,47}$` (1–48 chars). |',
		'| `name` | string | Required. 1–128 chars. |',
		'| `version` | string | 1–64 chars (default `"1.0.0"`). |',
		'| `category` | string | 1–64 chars (e.g. `"diagnostics"`, `"maintenance"`, `"general"`). |',
		'| `description` | string | Optional short description. |',
		'| `safety_snapshot` | bool | Take a `before-run-<slug>` safety snapshot before running (default `false`). |',
		'| `confirm` | bool | Prompt for confirmation before running (default `false`). |',
		'| `collect_bundle` | bool | Capture files written to `$LAB_BUNDLE_DIR` as a scrubbed downloadable zip (default `false`). |',
		'',
		'## Parameters (`[[params]]`)',
		'',
		'Exported as `LAB_PARAM_<UPPERCASE_KEY>`.',
		'',
		'- `key` (`^[a-z][a-z0-9_]{0,47}$`, unique), `label` (non-empty), `kind` (`"string"`, `"secret"`, `"bool"`, `"int"`, or `"enum"`).',
		'- `required` (default `false`), `scrub` (always `true` for `"secret"`), `member_visible` (must be `false` for `"secret"`), `allow_type_secret` (`"secret"` only, default `false`).',
		'- `default` (forbidden for `"secret"`), `values` (required unique non-empty strings for `"enum"`, forbidden otherwise), `pattern` (optional Rust regex <= 1,024 bytes), `os_only` (`["windows" | "linux" | "mac_os"]`), `requires_param` (acyclic param key), `help_md`.',
		'',
		'## OS scripts (`[os.windows]`, `[os.linux]`, `[os.mac_os]`)',
		'',
		'Define at least one OS table. Each table accepts:',
		'',
		'- `shell` (required): `"powershell"` or `"pwsh"` on `windows`; `"sh"`, `"bash"`, or `"pwsh"` on `linux` and `mac_os`.',
		'- `timeout_secs` (optional): `1`–`7200` (default `600`).',
		'- `script` (required, non-empty): script body.',
		'',
		'## Runtime environment variables',
		'',
		'Use `$env:VAR` in PowerShell / `pwsh` and `"$VAR"` in `sh` / `bash`.',
		'',
		'- `LAB_PARAM_<UPPER_KEY>`: resolved parameter value.',
		'- `LAB_PARAMS_JSON`: path to `0600` JSON file containing resolved parameters.',
		'- `LAB_LOG_DIR`: per-runbook guest log directory.',
		'- `LAB_RESULT_FILE`: optional structured JSON result file read back after execution.',
		'- `LAB_BUNDLE_DIR`: write diagnostic files here when `collect_bundle = true` (scrubbed in UTF-8 and UTF-16LE before zipping).',
		'',
		'## Minimal valid `.runbook.toml` example',
		'',
		markdownFence(MINIMAL_RUNBOOK_TOML_EXAMPLE, 'toml')
	];

	if (hasCurrent) {
		sections.push(
			'',
			'## Current runbook manifest to update',
			'',
			markdownFence(currentToml, 'toml')
		);
	}

	return `${sections.join('\n')}\n`;
}
