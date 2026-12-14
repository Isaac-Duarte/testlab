// Pure Markdown prompt builders for AI coding agents authoring Testlab Software Packs
// (`.pack.toml`) and standalone Runbook Scripts (`.runbook.toml`).
import packGuideMd from './prompts/pack-guide.md?raw';
import runbookGuideMd from './prompts/runbook-guide.md?raw';

export interface PackAgentPromptOptions {
	currentToml?: string;
	packName?: string;
	packSlug?: string;
}

export interface RunbookAgentPromptOptions {
	currentToml?: string;
	runbookName?: string;
	runbookSlug?: string;
}

/** Wrap `content` in a Markdown fenced code block longer than any backtick run inside it. */
export function markdownFence(content: string, language: string): string {
	let longest = 0;
	for (const match of content.matchAll(/`+/g)) {
		if (match[0].length > longest) longest = match[0].length;
	}
	const fence = '`'.repeat(Math.max(3, longest + 1));
	return `${fence}${language}\n${content.replace(/\r\n/g, '\n').replace(/\n+$/, '')}\n${fence}`;
}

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

function formatSubject(
	name?: string,
	slug?: string,
	fallback = 'the existing manifest below'
): string {
	const n = name?.trim();
	const s = slug?.trim();
	if (n) return `“${n}”${s ? ` (\`${s}\`)` : ''}`;
	return s ? `\`${s}\`` : fallback;
}

function buildPrompt(cfg: {
	title: string;
	kind: string;
	ext: string;
	navPath: string;
	guideMd: string;
	exampleToml: string;
	currentToml?: string;
	name?: string;
	slug?: string;
}): string {
	const current = cfg.currentToml?.trim() ?? '';
	const intro = current
		? `Update or extend the Testlab ${cfg.title} manifest for ${formatSubject(cfg.name, cfg.slug, `the existing ${cfg.kind} below`)}. Output a single complete, valid \`${cfg.ext}\` (\`schema_version = 1\`) ready to paste into **${cfg.navPath} → TOML** or import via **Import TOML**.`
		: `Author a Testlab ${cfg.title} manifest as a single complete, valid \`${cfg.ext}\` (\`schema_version = 1\`) ready to import in **${cfg.navPath} → Import TOML**.`;
	return (
		[
			`# Testlab ${cfg.title} (\`${cfg.ext}\`) Authoring Guide`,
			'',
			intro,
			'',
			cfg.guideMd.trim(),
			'',
			`## Minimal valid \`${cfg.ext}\` example`,
			'',
			markdownFence(cfg.exampleToml, 'toml'),
			...(current
				? ['', `## Current ${cfg.kind} manifest to update`, '', markdownFence(current, 'toml')]
				: [])
		].join('\n') + '\n'
	);
}

export const buildPackAgentPrompt = (options: PackAgentPromptOptions = {}): string =>
	buildPrompt({
		title: 'Software Pack',
		kind: 'pack',
		ext: '.pack.toml',
		navPath: 'Admin → Software',
		guideMd: packGuideMd,
		exampleToml: MINIMAL_PACK_TOML_EXAMPLE,
		currentToml: options.currentToml,
		name: options.packName,
		slug: options.packSlug
	});

export const buildRunbookAgentPrompt = (options: RunbookAgentPromptOptions = {}): string =>
	buildPrompt({
		title: 'Runbook Script',
		kind: 'runbook',
		ext: '.runbook.toml',
		navPath: 'Admin → Software → Runbooks',
		guideMd: runbookGuideMd,
		exampleToml: MINIMAL_RUNBOOK_TOML_EXAMPLE,
		currentToml: options.currentToml,
		name: options.runbookName,
		slug: options.runbookSlug
	});
