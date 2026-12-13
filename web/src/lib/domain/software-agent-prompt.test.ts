import { describe, expect, it } from 'vitest';
import {
	packManifestToToml,
	parsePackManifestToml,
	parseRunbookManifestToml,
	runbookManifestToToml,
	sanitizePackManifest,
	sanitizeRunbookManifest
} from '../../routes/(app)/admin/software/pack-editor/toml-codec.js';
import {
	buildPackAgentPrompt,
	buildRunbookAgentPrompt,
	markdownFence,
	MINIMAL_PACK_TOML_EXAMPLE,
	MINIMAL_RUNBOOK_TOML_EXAMPLE
} from './software-agent-prompt.js';

function extractCodeBlocks(markdown: string, lang: string): string[] {
	const blocks: string[] = [];
	const re = new RegExp('^(`{3,})' + lang + '\\n([\\s\\S]*?)\\n\\1$', 'gm');
	for (const m of markdown.matchAll(re)) {
		if (m[2] !== undefined) blocks.push(m[2]);
	}
	return blocks;
}

describe('software-agent-prompt', () => {
	it('computes safe markdown fences when content contains backticks', () => {
		expect(markdownFence('hello', 'toml')).toBe('```toml\nhello\n```');
		expect(markdownFence('line with ``` fence', 'toml')).toBe(
			'````toml\nline with ``` fence\n````'
		);
		expect(markdownFence('line with ```` four', 'toml')).toBe(
			'`````toml\nline with ```` four\n`````'
		);
	});

	it('produces a valid minimal .pack.toml example that parses and round-trips cleanly', () => {
		const parsed = parsePackManifestToml(MINIMAL_PACK_TOML_EXAMPLE);
		expect(parsed.schema_version).toBe(1);
		expect(parsed.slug).toBe('example-agent');
		expect(parsed.health.on_revert).toBe(true);
		expect(parsed.health.on_boot).toBe(false);
		expect(parsed.params?.map((p) => p.key)).toEqual(['tenant', 'reg_token']);
		expect(parsed.params?.[1]?.kind).toBe('secret');
		expect(parsed.params?.[1]?.scrub).toBe(true);
		expect(parsed.params?.[1]?.member_visible).toBe(false);
		expect(parsed.params?.[1]?.default).toBeUndefined();
		expect(parsed.install_options?.[0]?.key).toBe('start_on_first_boot');
		expect(parsed.install_options?.[0]?.defer_start).toBe(true);
		expect(parsed.os.linux?.mode).toBe('automatic');
		expect(parsed.os.linux?.artifact?.default_source).toBe('download');
		expect(parsed.os.linux?.artifact?.magic_check).toBe('elf_or_script');
		expect(parsed.os.linux?.install?.needs_artifact).toBe(true);
		expect(parsed.os.linux?.health_check?.script).toContain('LAB_RESULT_FILE');
		expect(parsed.os.linux?.uninstall?.script).toContain('systemctl');
		expect(parsed.os.linux?.logs?.paths?.[0]?.root).toBe('/var/log/example-agent');
		expect(parsed.os.linux?.logs?.native?.journald?.unit_patterns).toEqual(['*example-agent*']);
		expect(parsed.actions?.[0]?.slug).toBe('restart');
		expect(parsed.actions?.[0]?.os.linux?.shell).toBe('bash');

		const reparsed = parsePackManifestToml(packManifestToToml(parsed));
		expect(sanitizePackManifest(reparsed)).toEqual(sanitizePackManifest(parsed));
		// Ensure printf newline escape survived intact as literal `\n`, not a broken multiline string.
		expect(parsed.os.linux?.health_check?.script).toContain('Not installed."}\\n\'');
	});

	it('covers all real PackManifest schema sections, fields, enums, hooks, logs, and env vars', () => {
		const md = buildPackAgentPrompt();

		// Core schema & strict validation rules
		for (const needle of [
			'schema_version',
			'deny_unknown_fields',
			'[health]',
			'on_revert',
			'on_boot',
			'[[params]]',
			'allow_type_secret',
			'member_visible',
			'requires_param',
			'os_only',
			'help_md',
			'[[install_options]]',
			'defer_start',
			'[os.windows]',
			'[os.linux]',
			'[os.mac_os]',
			'automatic',
			'guided',
			'off',
			'powershell',
			'pwsh',
			'bash',
			'default_source',
			'default_url',
			'fallback_filename',
			'cache_ttl_hours',
			'magic_check',
			'pkg_xar',
			'elf_or_script',
			'tar_gz',
			'any_non_html',
			'max_bytes',
			'sha256_pin',
			'guest_cleanup',
			'pre_image_generalize',
			'health_check',
			'uninstall',
			'post_check_wait_secs',
			'needs_artifact',
			'deferred_cleared',
			'windows_event_log',
			'log_name_globs',
			'msi_match_regex',
			'max_events_per_source',
			'journald',
			'unit_patterns',
			'max_lines_per_unit',
			'macos_unified_log',
			'predicate',
			'[[actions]]',
			'requires_installed',
			'recheck_health',
			'LAB_PARAM_',
			'LAB_OPT_',
			'LAB_ARTIFACT',
			'LAB_LOG_DIR',
			'LAB_RESULT_FILE',
			'LAB_BUNDLE_DIR',
			'LAB_PARAMS_JSON'
		]) {
			expect(md, `missing ${needle}`).toContain(needle);
		}

		// Does not include current-pack section when omitted
		expect(md).not.toContain('## Current pack manifest to update');

		// All embedded JSON and TOML code blocks parse cleanly
		const jsonBlocks = extractCodeBlocks(md, 'json');
		expect(jsonBlocks.length).toBeGreaterThanOrEqual(1);
		for (const raw of jsonBlocks) {
			const obj = JSON.parse(raw) as Record<string, unknown>;
			expect(obj.state).toBe('installed');
			expect(obj.healthy).toBe(true);
		}

		const tomlBlocks = extractCodeBlocks(md, 'toml');
		expect(tomlBlocks).toHaveLength(1);
		expect(parsePackManifestToml(tomlBlocks[0] ?? '').slug).toBe('example-agent');
	});

	it('includes current pack TOML context safely when editing an existing pack', () => {
		const currentToml = `schema_version = 1
slug = "my-pack"
name = "My Pack"
version = "2.1.0"
category = "general"
description = "Uses \`\`\` backticks inside description."

[os.linux]
mode = "guided"

[os.linux.guided]
steps = ["Run \`\`\`sh\\necho hi\\n\`\`\`"]
`;
		const md = buildPackAgentPrompt({
			currentToml,
			packName: 'My Pack',
			packSlug: 'my-pack'
		});

		expect(md).toContain(
			'Update or extend the Testlab Software Pack manifest for “My Pack” (`my-pack`)'
		);
		expect(md).toContain('## Current pack manifest to update');
		// Embedded triple backticks trigger a 4-backtick fence
		expect(md).toContain('````toml\n');

		const tomlBlocks = extractCodeBlocks(md, 'toml');
		expect(tomlBlocks).toHaveLength(2);
		expect(parsePackManifestToml(tomlBlocks[1] ?? '').slug).toBe('my-pack');
	});

	it('produces a valid minimal .runbook.toml example and complete runbook agent guide', () => {
		const parsed = parseRunbookManifestToml(MINIMAL_RUNBOOK_TOML_EXAMPLE);
		expect(parsed.schema_version).toBe(1);
		expect(parsed.slug).toBe('net-diagnostics');
		expect(parsed.collect_bundle).toBe(true);
		expect(parsed.os.linux?.shell).toBe('bash');
		expect(parsed.os.windows?.shell).toBe('powershell');
		expect(
			sanitizeRunbookManifest(parseRunbookManifestToml(runbookManifestToToml(parsed)))
		).toEqual(sanitizeRunbookManifest(parsed));
		expect(parsed.os.linux?.script).toContain('bundle_written":true}\\n\'');

		const md = buildRunbookAgentPrompt();
		for (const needle of [
			'schema_version',
			'safety_snapshot',
			'confirm',
			'collect_bundle',
			'[[params]]',
			'[os.windows]',
			'[os.linux]',
			'[os.mac_os]',
			'LAB_PARAM_',
			'LAB_PARAMS_JSON',
			'LAB_LOG_DIR',
			'LAB_RESULT_FILE',
			'LAB_BUNDLE_DIR'
		]) {
			expect(md, `missing ${needle}`).toContain(needle);
		}
		expect(md).not.toContain('## Current runbook manifest to update');

		const tomlBlocks = extractCodeBlocks(md, 'toml');
		expect(tomlBlocks).toHaveLength(1);
		expect(parseRunbookManifestToml(tomlBlocks[0] ?? '').slug).toBe('net-diagnostics');
	});

	it('includes current runbook TOML context when provided', () => {
		const md = buildRunbookAgentPrompt({
			currentToml: MINIMAL_RUNBOOK_TOML_EXAMPLE,
			runbookName: 'Network diagnostics',
			runbookSlug: 'net-diagnostics'
		});
		expect(md).toContain('“Network diagnostics” (`net-diagnostics`)');
		expect(md).toContain('## Current runbook manifest to update');
		const tomlBlocks = extractCodeBlocks(md, 'toml');
		expect(tomlBlocks).toHaveLength(2);
	});
});
