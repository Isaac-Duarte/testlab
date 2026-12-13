import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
import type { MagicCheck } from '#lib/api/types/MagicCheck.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
import type { PackArtifactSpec } from '#lib/api/types/PackArtifactSpec.js';
import type { PackHookSpec } from '#lib/api/types/PackHookSpec.js';
import type { PackManifest } from '#lib/api/types/PackManifest.js';
import type { PackMode } from '#lib/api/types/PackMode.js';
import type { PackShell } from '#lib/api/types/PackShell.js';
import type { RunbookManifest } from '#lib/api/types/RunbookManifest.js';

export type PackEditorSection = 'overview' | 'os' | 'params' | 'actions' | 'toml';

export type OsHookKey = 'install' | 'health_check' | 'uninstall' | 'pre_image_generalize';

export type OsSectionKey = 'artifact' | OsHookKey | 'logs' | 'guided';

export interface ArtifactPatch {
	default_source?: ArtifactSource;
	default_url?: string;
	magic_check?: MagicCheck;
	fallback_filename?: string;
	cache_ttl_hours?: number;
	max_bytes?: number;
	sha256_pin?: string;
	guest_cleanup?: boolean;
}

export function cloneManifest(src: PackManifest): PackManifest {
	const c = JSON.parse(JSON.stringify(src)) as PackManifest;
	c.params ??= [];
	c.install_options ??= [];
	c.actions ??= [];
	c.os ??= {};
	c.required_node_labels ??= [];
	return c;
}

export function cloneRunbookManifest(src: RunbookManifest): RunbookManifest {
	const c = JSON.parse(JSON.stringify(src)) as RunbookManifest;
	c.params ??= [];
	c.os ??= {};
	return c;
}

export function defaultOsSpec(os: OsFamily): OsPackSpec {
	return {
		mode: 'off',
		shell: os === 'windows' ? 'powershell' : 'bash'
	};
}

export function defaultArtifactSpec(): PackArtifactSpec {
	return {
		default_source: 'none',
		cache_ttl_hours: 24,
		magic_check: 'auto',
		max_bytes: 512 * 1024 * 1024,
		guest_cleanup: true
	};
}

export function defaultShellForOs(os: OsFamily): PackShell {
	return os === 'windows' ? 'powershell' : 'bash';
}

export function shortModeBadge(mode: PackMode | undefined): string {
	switch (mode) {
		case 'automatic':
			return 'Auto';
		case 'guided':
			return 'Guided';
		case 'off':
		case undefined:
			return 'Off';
	}
}

export function scriptLineCount(script: string | undefined): number {
	if (!script || !script.trim()) return 0;
	return script.replace(/\r?\n$/, '').split(/\r?\n/).length;
}

export function hookSummary(hook: PackHookSpec | undefined, showStages = false): string {
	const lines = scriptLineCount(hook?.script);
	if (lines === 0) return 'Not configured';
	const parts = [`${lines} ${lines === 1 ? 'line' : 'lines'}`];
	if (hook?.timeout_secs) parts.push(`${hook.timeout_secs}s`);
	if (showStages && hook?.needs_artifact) parts.push('Stages file');
	return parts.join(' · ');
}

export function logsSummary(spec: OsPackSpec | undefined): string {
	const paths = spec?.logs?.paths?.length ?? 0;
	const parts: string[] = [];
	if (paths > 0) parts.push(`${paths} ${paths === 1 ? 'path' : 'paths'}`);
	if (spec?.logs?.native?.windows_event_log) parts.push('Event Log');
	if (spec?.logs?.native?.journald) parts.push('journald');
	if (spec?.logs?.native?.macos_unified_log) parts.push('Unified Log');
	if (scriptLineCount(spec?.logs?.script?.script) > 0) parts.push('Custom script');
	return parts.length > 0 ? parts.join(' · ') : 'Not configured';
}

export function artifactSummary(spec: OsPackSpec | undefined, cached: boolean): string {
	const src = spec?.artifact?.default_source ?? 'none';
	if (src === 'none') return 'No installer file';
	const parts: string[] = [src === 'download' ? 'Download' : 'Upload'];
	if (spec?.artifact?.magic_check && spec.artifact.magic_check !== 'none') {
		parts.push(spec.artifact.magic_check);
	}
	if (cached) parts.push('Cached');
	return parts.join(' · ');
}

/** Format an environment variable snippet matching the active shell interpreter. */
export function formatEnvInsert(shell: PackShell, envName: string): string {
	if (shell === 'powershell' || shell === 'pwsh') {
		return `$env:${envName}`;
	}
	return `"$${envName}"`;
}

export function packHookEnvVars(
	manifest: PackManifest,
	os: OsFamily,
	hook: OsHookKey | 'logs'
): string[] {
	const vars: string[] = [];
	if (hook === 'install') vars.push('LAB_ARTIFACT');
	vars.push('LAB_LOG_DIR');
	if (hook === 'health_check' || hook === 'pre_image_generalize') vars.push('LAB_RESULT_FILE');
	if (hook === 'logs') vars.push('LAB_BUNDLE_DIR');
	for (const p of manifest.params ?? []) {
		if (!p.key) continue;
		if (p.os_only && p.os_only.length > 0 && !p.os_only.includes(os)) continue;
		vars.push(`LAB_PARAM_${p.key.toUpperCase()}`);
	}
	if (hook === 'install') {
		for (const opt of manifest.install_options ?? []) {
			if (!opt.key) continue;
			if (opt.os_only && opt.os_only.length > 0 && !opt.os_only.includes(os)) continue;
			vars.push(`LAB_OPT_${opt.key.toUpperCase()}`);
		}
	}
	return vars;
}

export function parseCsvList(raw: string): string[] {
	return raw
		.split(',')
		.map((s) => s.trim())
		.filter(Boolean);
}

export function formatCsvList(list: string[] | undefined): string {
	return (list ?? []).join(', ');
}
