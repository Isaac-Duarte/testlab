import { gb } from '../format.js';

export const SETTING_NAMES: Record<string, string> = {
	agent_code_help: '“Where do I find the registration code?”',
	team_contact: 'Team contact on Help'
};

export const OS_NAMES: Record<string, string> = {
	windows: 'Windows',
	linux: 'Linux',
	mac_os: 'macOS'
};

export const METHOD_WORDS: Record<string, string> = {
	automatic: 'automatic',
	guided: 'guided steps',
	off: 'off'
};

/** "Windows automatic, Linux guided steps" from an agent profile entry's per-OS methods. */
export function methodsText(d: Record<string, unknown>): string {
	return Object.entries(OS_NAMES)
		.map(([k, label]) => {
			const m = d[k] as { method?: string } | null | undefined;
			return m?.method ? `${label} ${METHOD_WORDS[m.method] ?? m.method}` : '';
		})
		.filter(Boolean)
		.join(', ');
}

export const str = (v: unknown): string =>
	typeof v === 'string' ? v : typeof v === 'number' || typeof v === 'boolean' ? String(v) : '';

/** "40 s", "5 min", "1 h 5 min" from seconds. */
export function duration(secs: unknown): string {
	const s = typeof secs === 'number' ? Math.round(secs) : NaN;
	if (!Number.isFinite(s)) return '';
	if (s < 60) return `${s} s`;
	const m = Math.round(s / 60);
	if (m < 60) return `${m} min`;
	return `${Math.floor(m / 60)} h${m % 60 ? ` ${m % 60} min` : ''}`;
}

/** "settings.update" → "Settings update": the last resort for an action this file doesn't know. */
export function humanize(action: string): string {
	const t = action.replace(/[._]+/g, ' ').trim();
	return t.charAt(0).toUpperCase() + t.slice(1);
}

export function quotaText(q: unknown): string {
	if (!q || typeof q !== 'object') return '';
	const o = q as Record<string, unknown>;
	const mem = typeof o.max_memory_mib === 'number' ? gb(o.max_memory_mib) : '?';
	return `${String(o.max_vcpus)} vCPU, ${mem} RAM, ${String(o.max_disk_gib)} GB disk, ${String(o.max_running)} running`;
}

export function resourcesText(r: unknown): string {
	if (!r || typeof r !== 'object') return '';
	const o = r as Record<string, unknown>;
	const parts: string[] = [];
	if (typeof o.vcpus === 'number') parts.push(`${o.vcpus} vCPU`);
	if (typeof o.memory_mib === 'number') parts.push(`${gb(o.memory_mib)} RAM`);
	if (typeof o.disk_gib === 'number') parts.push(`${o.disk_gib} GB disk`);
	return parts.join(', ');
}

export function artifactDetails(d: Record<string, unknown>): string {
	return [str(d.file_name), OS_NAMES[str(d.os)] ? `for ${OS_NAMES[str(d.os)]}` : '']
		.filter(Boolean)
		.join(' ');
}
