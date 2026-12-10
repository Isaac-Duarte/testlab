// ControlUp agent: pure helpers for profiles and a machine's agent.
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
	{ key: 'linux', name: 'Linux', kind: 'linux', format: 'install script or .deb' },
	{ key: 'mac_os', name: 'macOS', kind: 'mac', format: '.pkg' }
];

const OS_NAMES: Record<OsFamily, string> = { windows: 'Windows', linux: 'Linux', mac_os: 'macOS' };

export function osName(os: OsFamily): string {
	return OS_NAMES[os] ?? os;
}

export const NO_GUIDED_STEPS = {
	other: 'No steps for this system yet. An admin can add them under Agent profiles.',
	/** In the profile editor itself, where pointing at Agent profiles makes no sense. */
	editor: 'No steps yet. Add at least one, or pick Off.'
};

/** `editor`: shown in the Agent profiles editor (no "go to Agent profiles"). */
export function noStepsText(where: 'machine' | 'editor' = 'machine'): string {
	return where === 'editor' ? NO_GUIDED_STEPS.editor : NO_GUIDED_STEPS.other;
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
	return AGENT_OSES.map(
		(o) => `${o.name}: ${methodLabel(p.methods[o.key].method).toLowerCase()}`
	).join(', ');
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
		case 'not_installed':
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
	['{installer}', 'installer path in the machine'],
	['{tenant}', 'the profile’s tenant'],
	['{code}', 'the registration code'],
	['{log}', 'install log path (picked up by Collect logs)']
];

export const DEFAULT_WINDOWS_COMMAND =
	'msiexec /i "{installer}" /qn DEVREGCODE="{code}" TENANT="{tenant}" ALLUSERS=1 /l*v "{log}"';

/** ControlUp's Linux install script, run as root. */
export const DEFAULT_LINUX_COMMAND = '/bin/sh "{installer}" -t "{tenant}" -d "{code}"';

/** ControlUp's macOS `.pkg` installer, run via macOS `installer(8)`. */
export const DEFAULT_MACOS_COMMAND = 'sudo installer -pkg "{installer}" -target /';

/** What a method switched to Automatic starts with, per OS. */
export const DEFAULT_COMMANDS: Record<OsFamily, string> = {
	windows: DEFAULT_WINDOWS_COMMAND,
	linux: DEFAULT_LINUX_COMMAND,
	mac_os: DEFAULT_MACOS_COMMAND
};

/** What "Collect logs" gathers, per OS. */
export function logsBlurb(os: OsFamily): string {
	switch (os) {
		case 'linux':
			return 'Zips the agent’s log files and its systemd journal for download.';
		case 'mac_os':
			return 'Zips the installer output and the agent’s log files from /Library/Logs and /var/log for download.';
		case 'windows':
			return 'Zips the agent’s log folders and its Windows Event Log entries for download.';
	}
}

/** ControlUp's official downloads ("download latest"), as labd defaults them. */
export const DEFAULT_DOWNLOAD_URLS: Record<OsFamily, string> = {
	windows: 'https://downloads.sip.controlup.com/agentmanagersetup.msi',
	linux: 'https://downloads.sip.controlup.com/sip-install-v2.sh',
	mac_os: 'https://downloads.sip.controlup.com/ControlUp%20Agent%20Manager.pkg'
};

export const SOURCE_LABELS: Record<InstallerSource, string> = {
	download: 'Download latest from ControlUp',
	upload: 'Use an uploaded installer'
};

/** Shown instead of a code until an admin asks to see it. */
export const MASKED_CODE = '••••••••';

export const DEFAULT_CODE_HELP = `Get the registration code from your ControlUp tenant admin and paste it with **Change code**. It’s stored encrypted; members never see it.`;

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
	const dl = (os: OsFamily) => ({
		source: 'download' as const,
		download_url: DEFAULT_DOWNLOAD_URLS[os]
	});
	return {
		name: '',
		tenant: '',
		code: '',
		group: '',
		proxy: '',
		proxy_test_ip: '',
		methods: {
			windows: {
				method: 'automatic',
				...dl('windows'),
				command: DEFAULT_WINDOWS_COMMAND,
				steps: []
			},
			linux: { method: 'off', ...dl('linux'), command: '', steps: [] },
			mac_os: { method: 'off', ...dl('mac_os'), command: '', steps: [] }
		}
	};
}

export function draftOf(p: AgentProfile): ProfileDraft {
	const m = (os: OsFamily): MethodDraft => {
		const x = p.methods[os];
		return {
			method: x.method,
			source: x.source,
			download_url: x.download_url,
			command: x.command,
			steps: [...x.steps]
		};
	};
	return {
		name: p.name,
		tenant: p.tenant ?? '',
		code: '',
		group: p.group ?? '',
		proxy: p.proxy ?? '',
		proxy_test_ip: p.proxy_test_ip ?? '',
		methods: { windows: m('windows'), linux: m('linux'), mac_os: m('mac_os') }
	};
}

export function methodInput(d: MethodDraft): AgentOsMethodInput {
	const out: AgentOsMethodInput = {
		method: d.method,
		source: d.source,
		command: d.command,
		steps: d.steps.map((s) => s.trim()).filter(Boolean)
	};
	if (d.download_url.trim()) out.download_url = d.download_url.trim();
	return out;
}

/** The required fields a draft still lacks, in form order ("a name", "the tenant", ...). */
export function missingFields(d: ProfileDraft, isNew: boolean): string[] {
	const out: string[] = [];
	if (!d.name.trim()) out.push('a name');
	if (!d.tenant.trim()) out.push('the tenant');
	if (isNew && !d.code.trim()) out.push('the registration code');
	return out;
}

/** "Needs a name, the tenant and the registration code." ('' when nothing is missing). */
export function missingText(fields: string[]): string {
	if (!fields.length) return '';
	const list =
		fields.length === 1
			? fields[0]
			: `${fields.slice(0, -1).join(', ')} and ${fields[fields.length - 1]}`;
	return `Needs ${list}.`;
}

/** Why the draft can't be saved yet, or '' when it can. */
export function draftProblem(d: ProfileDraft, isNew: boolean): string {
	if (!d.name.trim()) return 'Give the profile a name.';
	if (!d.tenant.trim()) return 'Enter the tenant.';
	// It goes into a command line as a host name: catch what labd would refuse (a pasted URL,
	// spaces, quotes) while it's typed, not after Save.
	if (/:\/\/|[\s/"'`]/.test(d.tenant.trim()))
		return 'Enter the tenant as the ControlUp console shows it, without https://, slashes or spaces.';
	if (isNew && !d.code.trim()) return 'Paste the registration code.';
	if (d.proxy.trim() && !/^[^\s:/]+(:[^\s:/]+)*:\d{1,5}$/.test(d.proxy.trim()))
		return 'Use host:port for the proxy, like proxy.example.com:8080.';
	if (d.proxy_test_ip.trim() && !d.proxy.trim()) return 'A proxy test IP needs a proxy too.';
	for (const o of AGENT_OSES) {
		const m = d.methods[o.key];
		if (m.method === 'automatic' && !m.command.trim())
			return `Add the install command for ${o.name}, or pick Guided or Off.`;
	}
	return '';
}

/** Move item `i` up (-1) or down (+1); a copy, unchanged at the ends. */
export function moveItem<T>(list: T[], i: number, dir: -1 | 1): T[] {
	const j = i + dir;
	const out = [...list];
	if (i < 0 || i >= out.length || j < 0 || j >= out.length) return out;
	const a = out[i];
	const b = out[j];
	if (a === undefined || b === undefined) return out;
	out[i] = b;
	out[j] = a;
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
