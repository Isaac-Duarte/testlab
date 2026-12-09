// Type-safe mapping between labd validation field names (e.g. "tenant", "windows.command")
// and the corresponding input element IDs and draft values in the profile editor.
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { MethodDraft, ProfileDraft } from '#lib/domain/agent.js';

const TOP_FIELD_IDS: Readonly<Record<string, string>> = {
	name: 'pname',
	tenant: 'ptenant',
	code: 'pcode',
	group: 'pgroup',
	proxy: 'pproxy',
	proxy_test_ip: 'pproxyip'
};

function parseOs(key: string): OsFamily | undefined {
	if (key === 'windows' || key === 'linux' || key === 'mac_os') return key;
	return undefined;
}

function methodFieldValue(m: MethodDraft, key: string): unknown {
	switch (key) {
		case 'command':
			return m.command;
		case 'download_url':
			return m.download_url;
		case 'steps':
			return m.steps;
		case 'method':
			return m.method;
		case 'source':
			return m.source;
		default:
			return null;
	}
}

/** Input element ID for a field labd names (`tenant`, `windows.command`, ...). */
export function fieldInputId(field: string): string | undefined {
	const [a = '', b] = field.split('.');
	if (b) {
		if (b === 'command') return `cmd-${a}`;
		if (b === 'download_url') return `dl-${a}`;
		if (b === 'steps') return `step-${a}-0`;
		return undefined;
	}
	return TOP_FIELD_IDS[a];
}

/** Serialized current value of a field in `draft`, used to clear inline errors once edited. */
export function draftFieldValue(draft: ProfileDraft, field: string): string {
	const [a = '', b] = field.split('.');
	if (b) {
		const os = parseOs(a);
		return JSON.stringify(os ? methodFieldValue(draft.methods[os], b) : null);
	}
	switch (a) {
		case 'name':
			return JSON.stringify(draft.name);
		case 'tenant':
			return JSON.stringify(draft.tenant);
		case 'code':
			return JSON.stringify(draft.code);
		case 'group':
			return JSON.stringify(draft.group);
		case 'proxy':
			return JSON.stringify(draft.proxy);
		case 'proxy_test_ip':
			return JSON.stringify(draft.proxy_test_ip);
		default:
			return 'null';
	}
}
