// ControlUp agent: pure helpers for profiles and a machine's agent (ADR-0002 #5, #6, #12, #13).
// The data comes from labd (#lib/api/agent.ts); this file only names and shapes it.
import type { AgentMethod } from '#lib/api/types/AgentMethod.js';
import type { AgentOsMethod } from '#lib/api/types/AgentOsMethod.js';
import type { AgentOsMethodInput } from '#lib/api/types/AgentOsMethodInput.js';
import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
import type { AgentState } from '#lib/api/types/AgentState.js';
import type { InstallerSource } from '#lib/api/types/InstallerSource.js';
import type { JobKind } from '#lib/api/types/JobKind.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { OsKind } from './catalog.js';

export const AGENT_OSES: { key: OsFamily; name: string; kind: OsKind; format: string }[] = [
	{ key: 'windows', name: 'Windows', kind: 'win', format: '.msi' },
	{ key: 'linux', name: 'Linux', kind: 'linux', format: '.deb' },
	{ key: 'chrome_os', name: 'ChromeOS', kind: 'cros', format: 'no installer yet' },
	{ key: 'mac_os', name: 'macOS', kind: 'mac', format: '.pkg' }
];

export function osName(os: OsFamily): string {
	return AGENT_OSES.find((o) => o.key === os)?.name ?? os;
}

export const NO_GUIDED_STEPS = {
	chrome_os: 'An admin hasn’t written the ChromeOS steps yet.',
	other: 'An admin hasn’t written the steps for this system yet.'
};

export function noStepsText(os: OsFamily): string {
	return os === 'chrome_os' ? NO_GUIDED_STEPS.chrome_os : NO_GUIDED_STEPS.other;
}

export function methodFor(p: Pick<AgentProfile, 'methods'>, os: OsFamily): AgentOsMethod {
	return p.methods[os];
}

export const METHOD_LABELS: Record<AgentMethod, string> = {
	automatic: 'Automatic',
	guided: 'Guided steps',
	off: 'Not available'
};

export function methodLabel(m: AgentMethod): string {
	return METHOD_LABELS[m];
}

/** Profiles that can put the agent on this OS (method isn't off). */
export function usableProfiles(profiles: AgentProfile[] | undefined, os: OsFamily): AgentProfile[] {
	return (profiles ?? []).filter((p) => p.methods[os].method !== 'off');
}

/** "Windows: Automatic, Linux: Not available, ..." for a profile tile. */
export function methodsLine(p: Pick<AgentProfile, 'methods'>): string {
	return AGENT_OSES.map((o) => `${o.name}: ${methodLabel(p.methods[o.key].method).toLowerCase()}`).join(', ');
}

export interface AgentLook {
	cls: 's-run' | 's-stop' | 's-busy' | 's-err';
	label: string;
	shape: 'circle' | 'square' | 'ring' | 'triangle';
}

export function agentLook(state: AgentState): AgentLook {
	switch (state) {
		case 'installed':
			return { cls: 's-run', label: 'Installed', shape: 'circle' };
		case 'installing':
			return { cls: 's-busy', label: 'Installing', shape: 'ring' };
		case 'failed':
			return { cls: 's-err', label: 'Install failed', shape: 'triangle' };
		default:
			return { cls: 's-stop', label: 'Not installed', shape: 'square' };
	}
}

/** Jobs on a machine after which its agent may have changed (refresh the Agent tab). */
export const AGENT_JOB_KINDS: ReadonlySet<JobKind> = new Set<JobKind>([
	'install_agent',
	'uninstall_agent',
	'check_agent',
	'collect_logs',
	'create_machine',
	'revert'
]);

export const COMMAND_PLACEHOLDERS: [string, string][] = [
	['{installer}', 'where Testlab put the installer inside the machine'],
	['{tenant}', 'the profile’s tenant'],
	['{code}', 'the registration code'],
	['{log}', 'where the installer writes its log (Collect logs picks it up)']
];

export const DEFAULT_WINDOWS_COMMAND = 'msiexec /i "{installer}" /qn DEVREGCODE="{code}" TENANT="{tenant}" ALLUSERS=1 /l*v "{log}"';

/** ControlUp's official downloads ("download latest"), as labd defaults them. */
export const DEFAULT_DOWNLOAD_URLS: Record<OsFamily, string> = {
	windows: 'https://downloads.sip.controlup.com/agentmanagersetup.msi',
	linux: 'https://downloads.sip.controlup.com/sip-install-v2.sh',
	chrome_os: '',
	mac_os: 'https://downloads.sip.controlup.com/ControlUp%20Agent%20Manager.pkg'
};

/** A made-up tenant in ControlUp's format. */
export const TENANT_EXAMPLE = 'dex-0123456789abcdef0123456789abcdef.sip.controlup.com';

/** Does the tenant look like ControlUp's dex-<32 hex>.sip.controlup.com? (A hint only.) */
export function tenantLooksUsual(t: string): boolean {
	return /^dex-[0-9a-f]{32}\.sip\.controlup\.com$/i.test(t.trim());
}

export const SOURCE_LABELS: Record<InstallerSource, string> = {
	download: 'Download latest from ControlUp',
	upload: 'Use an uploaded installer'
};

/** Shown instead of a code until an admin asks to see it. */
export const MASKED_CODE = '••••••••';

export const DEFAULT_CODE_HELP = `Ask whoever runs your ControlUp tenant for the registration code, then paste it here with **Change code**. Testlab stores it encrypted; teammates never need it.`;

// ---- Profile editor draft ----

export interface MethodDraft {
	method: AgentMethod;
	source: InstallerSource;
	download_url: string;
	command: string;
	steps: string[];
}

export interface ProfileDraft {
	name: string;
	tenant: string;
	/** A new registration code; empty = keep the stored one. */
	code: string;
	/** Optional ControlUp device group (GROUP= / -g); empty = none. */
	group: string;
	/** Optional proxy host:port (PROXY= / -p); empty = none. */
	proxy: string;
	/** Linux only (-x): an IP to test the proxy with; needs a proxy. */
	proxy_test_ip: string;
	methods: Record<OsFamily, MethodDraft>;
}

/** What a new profile starts as (mirrors labd's defaults for omitted OSes). */
export function newDraft(): ProfileDraft {
	const dl = (os: OsFamily) => ({ source: 'download' as const, download_url: DEFAULT_DOWNLOAD_URLS[os] });
	return {
		name: '',
		tenant: '',
		code: '',
		group: '',
		proxy: '',
		proxy_test_ip: '',
		methods: {
			windows: { method: 'automatic', ...dl('windows'), command: DEFAULT_WINDOWS_COMMAND, steps: [] },
			linux: { method: 'off', ...dl('linux'), command: '', steps: [] },
			chrome_os: { method: 'guided', source: 'upload', download_url: '', command: '', steps: [] },
			mac_os: { method: 'off', ...dl('mac_os'), command: '', steps: [] }
		}
	};
}

export function draftOf(p: AgentProfile): ProfileDraft {
	const m = (os: OsFamily): MethodDraft => {
		const x = p.methods[os];
		return { method: x.method, source: x.source, download_url: x.download_url, command: x.command, steps: [...x.steps] };
	};
	return {
		name: p.name,
		tenant: p.tenant ?? '',
		code: '',
		group: p.group ?? '',
		proxy: p.proxy ?? '',
		proxy_test_ip: p.proxy_test_ip ?? '',
		methods: { windows: m('windows'), linux: m('linux'), chrome_os: m('chrome_os'), mac_os: m('mac_os') }
	};
}

export function methodInput(d: MethodDraft): AgentOsMethodInput {
	const out: AgentOsMethodInput = { method: d.method, source: d.source, command: d.command, steps: d.steps.map((s) => s.trim()).filter(Boolean) };
	if (d.download_url.trim()) out.download_url = d.download_url.trim();
	return out;
}

/** Why the draft can't be saved yet, or '' when it can. */
export function draftProblem(d: ProfileDraft, isNew: boolean): string {
	if (!d.name.trim()) return 'Give the profile a name.';
	if (!d.tenant.trim()) return 'Say which tenant it reports to.';
	if (isNew && !d.code.trim()) return 'Paste the registration code.';
	if (d.proxy.trim() && !/^[^\s:/]+(:[^\s:/]+)*:\d{1,5}$/.test(d.proxy.trim())) return 'Write the proxy as host:port, e.g. proxy.example.com:8080.';
	if (d.proxy_test_ip.trim() && !d.proxy.trim()) return 'A proxy test IP needs a proxy too.';
	for (const o of AGENT_OSES) {
		const m = d.methods[o.key];
		if (m.method === 'automatic' && !m.command.trim()) return `Add the install command for ${o.name}, or pick Guided or Off.`;
	}
	return '';
}

/** Move item `i` up (-1) or down (+1); a copy, unchanged at the ends. */
export function moveItem<T>(list: T[], i: number, dir: -1 | 1): T[] {
	const j = i + dir;
	if (i < 0 || i >= list.length || j < 0 || j >= list.length) return [...list];
	const out = [...list];
	[out[i], out[j]] = [out[j], out[i]];
	return out;
}

/** "48.2 MB" */
export function fileSize(bytes: number): string {
	if (bytes < 1024) return `${bytes} B`;
	const units = ['KB', 'MB', 'GB'];
	let v = bytes / 1024;
	let u = 0;
	while (v >= 1024 && u < units.length - 1) {
		v /= 1024;
		u++;
	}
	return `${v >= 100 ? Math.round(v) : v.toFixed(1)} ${units[u]}`;
}

export function shortSha(sha: string): string {
	return sha.slice(0, 12);
}
