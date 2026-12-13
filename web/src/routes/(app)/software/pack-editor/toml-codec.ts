// Lossless TOML <-> PackManifest / RunbookManifest conversion powered by `smol-toml`.
// Normalizes legacy aliases (`install_options[].os` -> `os_only`) and omits empty optional
// fields so round-trips between visual tabs and the TOML tab stay clean and valid.
import { parse, stringify } from 'smol-toml';
import type { InstallOptionDef } from '#lib/api/types/InstallOptionDef.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
import type { PackHookSpec } from '#lib/api/types/PackHookSpec.js';
import type { PackManifest } from '#lib/api/types/PackManifest.js';
import type { ParamDef } from '#lib/api/types/ParamDef.js';
import type { RunbookManifest } from '#lib/api/types/RunbookManifest.js';
import { parseNodeLabels } from '#lib/domain/nodes.js';
import { emptyPackManifest, emptyRunbookManifest } from '#lib/domain/packs.js';
import { cloneManifest, cloneRunbookManifest } from './pack-manifest.js';

type PlainObj = Record<string, unknown>;

function stripUndefined(val: unknown): unknown {
	if (Array.isArray(val)) {
		return val.map(stripUndefined).filter((v) => v !== undefined);
	}
	if (val !== null && typeof val === 'object') {
		const out: PlainObj = {};
		for (const [k, v] of Object.entries(val as PlainObj)) {
			if (v === undefined) continue;
			const cleaned = stripUndefined(v);
			if (cleaned === undefined) continue;
			out[k] = cleaned;
		}
		return out;
	}
	return val;
}

function cleanHook(hook: PackHookSpec | undefined): PackHookSpec | undefined {
	if (!hook || !hook.script.trim()) return undefined;
	const out: PackHookSpec = {
		needs_artifact: Boolean(hook.needs_artifact),
		script: hook.script
	};
	if (hook.shell) out.shell = hook.shell;
	if (hook.timeout_secs !== undefined && Number.isFinite(hook.timeout_secs)) {
		out.timeout_secs = Math.trunc(hook.timeout_secs);
	}
	if (hook.post_check_wait_secs !== undefined && Number.isFinite(hook.post_check_wait_secs)) {
		out.post_check_wait_secs = Math.trunc(hook.post_check_wait_secs);
	}
	return out;
}

function cleanParam(p: ParamDef): ParamDef {
	const isSecret = p.kind === 'secret';
	const out: ParamDef = {
		key: p.key.trim(),
		label: p.label.trim(),
		kind: p.kind,
		required: Boolean(p.required),
		scrub: isSecret ? true : Boolean(p.scrub),
		member_visible: isSecret ? false : Boolean(p.member_visible)
	};
	if (isSecret && p.allow_type_secret) out.allow_type_secret = true;
	if (!isSecret && p.default !== undefined && p.default !== '') out.default = p.default;
	if (p.kind === 'enum' && p.values && p.values.length > 0) out.values = [...p.values];
	if (p.pattern?.trim()) out.pattern = p.pattern.trim();
	if (p.os_only && p.os_only.length > 0) out.os_only = [...p.os_only];
	if (p.requires_param?.trim()) out.requires_param = p.requires_param.trim();
	if (p.help_md?.trim()) out.help_md = p.help_md.trim();
	return out;
}

function cleanOption(opt: InstallOptionDef): InstallOptionDef {
	const out: InstallOptionDef = {
		key: opt.key.trim(),
		label: opt.label.trim(),
		kind: opt.kind,
		defer_start: Boolean(opt.defer_start)
	};
	if (opt.default !== undefined && opt.default !== '') out.default = opt.default;
	if (opt.kind === 'enum' && opt.values && opt.values.length > 0) out.values = [...opt.values];
	if (opt.os_only && opt.os_only.length > 0) out.os_only = [...opt.os_only];
	if (opt.help_md?.trim()) out.help_md = opt.help_md.trim();
	return out;
}

function cleanOsSpec(spec: OsPackSpec): OsPackSpec {
	const out: OsPackSpec = { mode: spec.mode };
	if (spec.shell) out.shell = spec.shell;
	if (spec.artifact) {
		const a = { ...spec.artifact };
		if (!a.default_url?.trim()) delete a.default_url;
		if (!a.fallback_filename?.trim()) delete a.fallback_filename;
		if (!a.sha256_pin?.trim()) delete a.sha256_pin;
		out.artifact = a;
	}
	const install = cleanHook(spec.install);
	if (install) out.install = install;
	const health = cleanHook(spec.health_check);
	if (health) out.health_check = health;
	const gen = cleanHook(spec.pre_image_generalize);
	if (gen) out.pre_image_generalize = gen;
	const uninst = cleanHook(spec.uninstall);
	if (uninst) out.uninstall = uninst;

	if (spec.logs) {
		const paths = (spec.logs.paths ?? []).filter((r) => r.root.trim().length > 0);
		const native = spec.logs.native
			? {
					...(spec.logs.native.windows_event_log
						? { windows_event_log: spec.logs.native.windows_event_log }
						: {}),
					...(spec.logs.native.journald ? { journald: spec.logs.native.journald } : {}),
					...(spec.logs.native.macos_unified_log
						? { macos_unified_log: spec.logs.native.macos_unified_log }
						: {})
				}
			: undefined;
		const hasNative = native && Object.keys(native).length > 0;
		const customScript = cleanHook(spec.logs.script);
		if (paths.length > 0 || hasNative || customScript) {
			out.logs = {
				...(paths.length > 0 ? { paths } : {}),
				...(hasNative ? { native } : {}),
				...(customScript ? { script: customScript } : {})
			};
		}
	}

	const steps = (spec.guided?.steps ?? []).map((s) => s.trim()).filter(Boolean);
	if (steps.length > 0) {
		out.guided = { steps };
	}
	return out;
}

function cleanAction(act: PackActionDef): PackActionDef {
	const osOut: PackActionDef['os'] = {};
	for (const os of ['windows', 'linux', 'mac_os'] as const) {
		const cleaned = cleanHook(act.os[os]);
		if (cleaned) osOut[os] = cleaned;
	}
	const params = (act.params ?? []).map(cleanParam);
	return {
		slug: act.slug.trim(),
		label: act.label.trim(),
		description: act.description.trim(),
		confirm: Boolean(act.confirm),
		requires_installed: Boolean(act.requires_installed),
		recheck_health: Boolean(act.recheck_health),
		...(params.length > 0 ? { params } : {}),
		os: osOut
	};
}

/** Normalize a PackManifest before saving or serializing to TOML. */
export function sanitizePackManifest(src: PackManifest): PackManifest {
	const m = cloneManifest(src);
	const os: PackManifest['os'] = {};
	for (const family of ['windows', 'linux', 'mac_os'] as const) {
		const spec = m.os[family];
		if (spec) os[family] = cleanOsSpec(spec);
	}
	const params = (m.params ?? []).map(cleanParam);
	const options = (m.install_options ?? []).map(cleanOption);
	const actions = (m.actions ?? []).map(cleanAction);
	const requiredNodeLabels = parseNodeLabels((m.required_node_labels ?? []).join(' '));
	return {
		schema_version: m.schema_version || 1,
		slug: m.slug.trim(),
		name: m.name.trim(),
		version: m.version.trim() || '1.0.0',
		category: m.category.trim() || 'general',
		description: m.description.trim(),
		health: {
			on_revert: Boolean(m.health?.on_revert),
			on_boot: Boolean(m.health?.on_boot)
		},
		...(params.length > 0 ? { params } : {}),
		...(options.length > 0 ? { install_options: options } : {}),
		os,
		...(actions.length > 0 ? { actions } : {}),
		...(requiredNodeLabels.length > 0 ? { required_node_labels: requiredNodeLabels } : {})
	};
}

/** Serialize a PackManifest into clean TOML for the live TOML tab. */
export function packManifestToToml(src: PackManifest): string {
	const clean = stripUndefined(sanitizePackManifest(src)) as PlainObj;
	return stringify(clean);
}

/** Parse TOML text into a normalized PackManifest, throwing a readable error on failure. */
export function parsePackManifestToml(tomlText: string): PackManifest {
	const raw = parse(tomlText) as PlainObj;
	const base = emptyPackManifest();
	const rawParams = Array.isArray(raw.params) ? (raw.params as PlainObj[]) : [];
	const params: ParamDef[] = rawParams.map((p) => {
		const kind = (p.kind as ParamDef['kind']) ?? 'string';
		return {
			key: typeof p.key === 'string' ? p.key : '',
			label: typeof p.label === 'string' ? p.label : '',
			kind,
			required: Boolean(p.required),
			scrub: kind === 'secret' ? true : Boolean(p.scrub),
			member_visible: kind === 'secret' ? false : Boolean(p.member_visible),
			...(p.allow_type_secret ? { allow_type_secret: true } : {}),
			...(p.default !== undefined ? { default: p.default } : {}),
			...(Array.isArray(p.values) ? { values: p.values.map(String) } : {}),
			...(typeof p.pattern === 'string' ? { pattern: p.pattern } : {}),
			...(Array.isArray(p.os_only) ? { os_only: p.os_only as OsFamily[] } : {}),
			...(typeof p.requires_param === 'string' ? { requires_param: p.requires_param } : {}),
			...(typeof p.help_md === 'string' ? { help_md: p.help_md } : {})
		};
	});

	const rawOpts = Array.isArray(raw.install_options) ? (raw.install_options as PlainObj[]) : [];
	const install_options: InstallOptionDef[] = rawOpts.map((o) => {
		// Accept both canonical `os_only` and TOML alias `os` (matching Rust serde alias).
		const osList = Array.isArray(o.os_only)
			? (o.os_only as OsFamily[])
			: Array.isArray(o.os)
				? (o.os as OsFamily[])
				: undefined;
		return {
			key: typeof o.key === 'string' ? o.key : '',
			label: typeof o.label === 'string' ? o.label : '',
			kind: (o.kind as InstallOptionDef['kind']) ?? 'bool',
			defer_start: Boolean(o.defer_start),
			...(o.default !== undefined ? { default: o.default } : {}),
			...(Array.isArray(o.values) ? { values: o.values.map(String) } : {}),
			...(osList && osList.length > 0 ? { os_only: osList } : {}),
			...(typeof o.help_md === 'string' ? { help_md: o.help_md } : {})
		};
	});

	const rawHealth = (raw.health as PlainObj | undefined) ?? {};
	const rawOs = (raw.os as PackManifest['os'] | undefined) ?? {};
	const rawActions = Array.isArray(raw.actions) ? (raw.actions as PackActionDef[]) : [];
	const requiredNodeLabels = Array.isArray(raw.required_node_labels)
		? parseNodeLabels(raw.required_node_labels.map(String).join(' '))
		: [];

	const manifest: PackManifest = {
		schema_version:
			typeof raw.schema_version === 'number' ? raw.schema_version : base.schema_version,
		slug: typeof raw.slug === 'string' ? raw.slug : '',
		name: typeof raw.name === 'string' ? raw.name : '',
		version: typeof raw.version === 'string' ? raw.version : '1.0.0',
		category: typeof raw.category === 'string' ? raw.category : 'general',
		description: typeof raw.description === 'string' ? raw.description : '',
		health: {
			on_revert: rawHealth.on_revert !== undefined ? Boolean(rawHealth.on_revert) : true,
			on_boot: Boolean(rawHealth.on_boot)
		},
		params,
		install_options,
		os: cloneManifest({ ...base, os: rawOs }).os,
		actions: rawActions.map((a) => {
			const actOs: PackActionDef['os'] = {};
			for (const family of ['windows', 'linux', 'mac_os'] as const) {
				const hk = cleanHook(a.os?.[family]);
				if (hk) actOs[family] = hk;
			}
			const actParams = Array.isArray(a.params)
				? (a.params as PlainObj[]).map((p) =>
						cleanParam({
							key: typeof p.key === 'string' ? p.key : '',
							label: typeof p.label === 'string' ? p.label : '',
							kind: (p.kind as ParamDef['kind']) ?? 'string',
							required: Boolean(p.required),
							scrub: Boolean(p.scrub),
							member_visible: Boolean(p.member_visible),
							...(p.default !== undefined ? { default: p.default } : {}),
							...(Array.isArray(p.values) ? { values: p.values.map(String) } : {}),
							...(typeof p.pattern === 'string' ? { pattern: p.pattern } : {}),
							...(Array.isArray(p.os_only) ? { os_only: p.os_only as OsFamily[] } : {}),
							...(typeof p.requires_param === 'string' ? { requires_param: p.requires_param } : {}),
							...(typeof p.help_md === 'string' ? { help_md: p.help_md } : {})
						})
					)
				: [];
			return {
				slug: a.slug ?? '',
				label: a.label ?? '',
				description: a.description ?? '',
				confirm: Boolean(a.confirm),
				requires_installed: a.requires_installed ?? true,
				recheck_health: a.recheck_health ?? false,
				params: actParams,
				os: actOs
			};
		}),
		required_node_labels: requiredNodeLabels
	};
	return cloneManifest(manifest);
}

/** Normalize a RunbookManifest before saving or serializing to TOML. */
export function sanitizeRunbookManifest(src: RunbookManifest): RunbookManifest {
	const m = cloneRunbookManifest(src);
	const osOut: RunbookManifest['os'] = {};
	for (const family of ['windows', 'linux', 'mac_os'] as const) {
		const cleaned = cleanHook(m.os[family]);
		if (cleaned) osOut[family] = cleaned;
	}
	const params = (m.params ?? []).map(cleanParam);
	return {
		schema_version: m.schema_version || 1,
		slug: m.slug.trim(),
		name: m.name.trim(),
		version: m.version.trim() || '1.0.0',
		category: m.category.trim() || 'diagnostics',
		description: m.description.trim(),
		safety_snapshot: Boolean(m.safety_snapshot),
		confirm: Boolean(m.confirm),
		collect_bundle: Boolean(m.collect_bundle),
		...(params.length > 0 ? { params } : {}),
		os: osOut
	};
}

export function runbookManifestToToml(src: RunbookManifest): string {
	const clean = stripUndefined(sanitizeRunbookManifest(src)) as PlainObj;
	return stringify(clean);
}

export function parseRunbookManifestToml(tomlText: string): RunbookManifest {
	const raw = parse(tomlText) as PlainObj;
	const base = emptyRunbookManifest();
	const rawParams = Array.isArray(raw.params) ? (raw.params as PlainObj[]) : [];
	const params: ParamDef[] = rawParams.map((p) => {
		const kind = (p.kind as ParamDef['kind']) ?? 'string';
		return {
			key: typeof p.key === 'string' ? p.key : '',
			label: typeof p.label === 'string' ? p.label : '',
			kind,
			required: Boolean(p.required),
			scrub: kind === 'secret' ? true : Boolean(p.scrub),
			member_visible: kind === 'secret' ? false : Boolean(p.member_visible),
			...(p.allow_type_secret ? { allow_type_secret: true } : {}),
			...(p.default !== undefined ? { default: p.default } : {}),
			...(Array.isArray(p.values) ? { values: p.values.map(String) } : {}),
			...(typeof p.pattern === 'string' ? { pattern: p.pattern } : {}),
			...(Array.isArray(p.os_only) ? { os_only: p.os_only as OsFamily[] } : {}),
			...(typeof p.requires_param === 'string' ? { requires_param: p.requires_param } : {}),
			...(typeof p.help_md === 'string' ? { help_md: p.help_md } : {})
		};
	});
	const rawOs = (raw.os as RunbookManifest['os'] | undefined) ?? {};
	return cloneRunbookManifest({
		schema_version:
			typeof raw.schema_version === 'number' ? raw.schema_version : base.schema_version,
		slug: typeof raw.slug === 'string' ? raw.slug : '',
		name: typeof raw.name === 'string' ? raw.name : '',
		version: typeof raw.version === 'string' ? raw.version : '1.0.0',
		category: typeof raw.category === 'string' ? raw.category : 'diagnostics',
		description: typeof raw.description === 'string' ? raw.description : '',
		safety_snapshot: Boolean(raw.safety_snapshot),
		confirm: Boolean(raw.confirm),
		collect_bundle: Boolean(raw.collect_bundle),
		params,
		os: rawOs
	});
}
