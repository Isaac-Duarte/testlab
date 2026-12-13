import { describe, expect, it } from 'vitest';
import { emptyPackManifest, emptyRunbookManifest } from '#lib/domain/packs.js';
import {
	formatEnvInsert,
	hookSummary,
	logsSummary,
	packHookEnvVars,
	shortModeBadge
} from './pack-manifest.js';
import {
	packManifestToToml,
	parsePackManifestToml,
	parseRunbookManifestToml,
	runbookManifestToToml
} from './toml-codec.js';

describe('toml-codec and workspace helpers', () => {
	it('parses complex multi-OS TOML with legacy install_options.os alias, native logs, and action params', () => {
		const sampleToml = `
schema_version = 1
slug = "edge-agent"
name = "Edge Agent"
version = "1.0.0"
category = "endpoint-agent"
description = "Cross-platform agent."
required_node_labels = ["gpu", "lab-dmz"]

[health]
on_revert = true
on_boot = false

[[params]]
key = "reg_code"
label = "Registration code"
kind = "secret"
required = true
scrub = false
member_visible = true
help_md = "Copy verbatim."

[[install_options]]
key = "start_on_first_boot"
label = "Start on first boot"
kind = "bool"
default = false
os = ["windows"]
defer_start = true

[os.windows]
mode = "automatic"
shell = "powershell"

[os.windows.install]
timeout_secs = 1200
post_check_wait_secs = 90
needs_artifact = true
script = "Write-Output 'ok'"

[[os.windows.logs.paths]]
root = 'C:\\ProgramData\\EdgeAgent'
extensions = [".log"]
include_rotated = true

[os.windows.logs.native.windows_event_log]
output_file = "Event Log/events.txt"
providers = ["Edge Agent"]
log_name_globs = ["*Edge*"]
max_events_per_source = 2500

[[actions]]
slug = "set-log-level"
label = "Set log level"
description = "Switch verbosity."
confirm = false
requires_installed = true
recheck_health = false

[[actions.params]]
key = "level"
label = "Log level"
kind = "enum"
values = ["info", "debug"]
default = "debug"
required = true

[actions.os.windows]
shell = "powershell"
timeout_secs = 60
script = "Write-Output $env:LAB_PARAM_LEVEL"
`;

		const parsed = parsePackManifestToml(sampleToml);
		expect(parsed.slug).toBe('edge-agent');
		// Secret guardrails enforced during parse.
		expect(parsed.params?.[0]?.scrub).toBe(true);
		expect(parsed.params?.[0]?.member_visible).toBe(false);
		expect(parsed.params?.[0]?.help_md).toBe('Copy verbatim.');
		// Legacy `os` alias normalized to `os_only`.
		expect(parsed.install_options?.[0]?.os_only).toEqual(['windows']);
		expect(parsed.os.windows?.logs?.native?.windows_event_log?.providers).toEqual(['Edge Agent']);
		expect(parsed.actions?.[0]?.params?.[0]?.values).toEqual(['info', 'debug']);
		expect(parsed.required_node_labels).toEqual(['gpu', 'lab-dmz']);

		// Round-trip back to TOML and re-parse losslessly.
		const toml = packManifestToToml(parsed);
		const reparsed = parsePackManifestToml(toml);
		expect(reparsed).toEqual(parsed);
	});

	it('round-trips runbook manifests through TOML', () => {
		const rb = {
			...emptyRunbookManifest(),
			slug: 'net-diag',
			name: 'Network diagnostics',
			collect_bundle: true,
			os: {
				linux: { shell: 'sh' as const, needs_artifact: false, timeout_secs: 180, script: 'echo ok' }
			}
		};
		const toml = runbookManifestToToml(rb);
		const back = parseRunbookManifestToml(toml);
		expect(back.slug).toBe('net-diag');
		expect(back.collect_bundle).toBe(true);
		expect(back.os.linux?.script).toBe('echo ok');
	});

	it('formats shell-appropriate env-var insertions and summaries', () => {
		expect(formatEnvInsert('powershell', 'LAB_ARTIFACT')).toBe('$env:LAB_ARTIFACT');
		expect(formatEnvInsert('sh', 'LAB_ARTIFACT')).toBe('"$LAB_ARTIFACT"');
		expect(shortModeBadge('automatic')).toBe('Auto');
		expect(shortModeBadge('guided')).toBe('Guided');
		expect(shortModeBadge('off')).toBe('Off');
		expect(hookSummary({ script: 'a\nb\nc', needs_artifact: true, timeout_secs: 90 }, true)).toBe(
			'3 lines · 90s · Stages file'
		);
		expect(
			logsSummary({
				mode: 'automatic',
				logs: {
					paths: [{ root: '/var/log/a', include_rotated: true }],
					native: { journald: { unit_patterns: ['*a*'], max_lines_per_unit: 1000 } }
				}
			})
		).toBe('1 path · journald');

		const m = {
			...emptyPackManifest(),
			params: [
				{
					key: 'proxy_test_ip',
					label: 'Proxy test IP',
					kind: 'string' as const,
					required: false,
					scrub: false,
					member_visible: false,
					os_only: ['linux' as const]
				}
			]
		};
		expect(packHookEnvVars(m, 'windows', 'install')).not.toContain('LAB_PARAM_PROXY_TEST_IP');
		expect(packHookEnvVars(m, 'linux', 'install')).toContain('LAB_PARAM_PROXY_TEST_IP');
	});
});
