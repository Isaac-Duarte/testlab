// What a member can create, and how machines are named in the UI.
//
// The list of operating systems, whether each can be used right now (and why not), the
// "ready in" minutes and the size presets come from labd (`GET /api/catalog`). This file only
// adds presentation: icon family, group, name prefix, terminal vs desktop. `KNOWN` also gives
// machine cards a label for their `os_variant` without loading the catalog.
import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
import type { CatalogPreset } from '#lib/api/types/CatalogPreset.js';
import type { Estimate } from '#lib/api/types/Estimate.js';
import type { ImageSetup } from '#lib/api/types/ImageSetup.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { SizePreset } from '#lib/api/types/SizePreset.js';

/** Visual family: drives the icon and its colour. */
export type OsKind = 'win' | 'linux' | 'cros' | 'mac' | 'gpu';

export const OS_GROUPS = ['Windows', 'Linux', 'ChromeOS, graphics and Mac'] as const;
export type OsGroup = (typeof OS_GROUPS)[number];

export interface OsChoice {
	/** Catalog id sent as `os_variant`. */
	id: string;
	os: OsFamily;
	kind: OsKind;
	name: string;
	/** What it's good for (second line on the tile). */
	desc: string;
	group: OsGroup;
	/** Minutes to ready, for "Ready in about 6 min": this host's recent runs, else the catalog's. */
	minutes: number;
	/** `minutes` is the catalog's figure (no runs on this host yet): a busy host takes longer. */
	fromCatalog?: boolean;
	/** Opens in a terminal rather than a desktop. */
	terminal?: boolean;
	gpu?: boolean;
	/** Short prefix for suggested names, e.g. "win11". */
	prefix: string;
	/** Can't be created right now, with the reason in plain words (from labd). */
	unavailable?: string;
	/** How its base image is made; tells admins what to do on the Images screen. */
	setup: ImageSetup;
	/** The smallest size labd accepts for it (catalog.yaml `min`). */
	min?: Resources;
}

/** Presentation for the catalog ids we know; anything else gets sensible defaults. */
const KNOWN: Record<string, { name: string; kind: OsKind; prefix: string; terminal?: boolean; gpu?: boolean }> = {
	'win11-24h2': { name: 'Windows 11', kind: 'win', prefix: 'win11' },
	'win10-22h2': { name: 'Windows 10', kind: 'win', prefix: 'win10' },
	'winsrv-2025': { name: 'Windows Server 2025', kind: 'win', prefix: 'srv2025' },
	'winsrv-2022': { name: 'Windows Server 2022', kind: 'win', prefix: 'srv2022' },
	'ubuntu-24.04-desktop': { name: 'Ubuntu Desktop 24.04', kind: 'linux', prefix: 'ubuntu-desk' },
	'ubuntu-24.04-server': { name: 'Ubuntu Server 24.04', kind: 'linux', prefix: 'ubuntu-srv', terminal: true },
	'fedora-45-workstation': { name: 'Fedora 45 Workstation', kind: 'linux', prefix: 'fedora' },
	'chromeos-flex': { name: 'ChromeOS Flex', kind: 'cros', prefix: 'chromeos' },
	'gpu-desktop-ubuntu-24.04': { name: 'GPU Linux desktop', kind: 'gpu', prefix: 'gpu-desktop', gpu: true },
	'macos-15': { name: 'macOS 15', kind: 'mac', prefix: 'macos' }
};

const FAMILY_NAMES: Record<OsFamily, string> = {
	windows: 'Windows',
	linux: 'Linux',
	chrome_os: 'ChromeOS',
	mac_os: 'macOS'
};

export function kindOf(os: OsFamily, gpu = false): OsKind {
	if (gpu && os === 'linux') return 'gpu';
	return os === 'windows' ? 'win' : os === 'linux' ? 'linux' : os === 'chrome_os' ? 'cros' : 'mac';
}

export function groupOf(kind: OsKind): OsGroup {
	return kind === 'win' ? 'Windows' : kind === 'linux' ? 'Linux' : 'ChromeOS, graphics and Mac';
}

/** "ubuntu-24.04-server" → "ubuntu-24" style prefix for unknown ids (letters, digits, '-'). */
function prefixFor(id: string): string {
	const p = id.split(/[^a-z0-9]+/i).filter(Boolean).slice(0, 2).join('-').toLowerCase();
	return p || 'machine';
}

/** One wizard choice from a catalog entry. */
export function choiceFrom(c: CatalogOs): OsChoice {
	const k = KNOWN[c.id];
	const kind = k?.kind ?? kindOf(c.os);
	return {
		id: c.id,
		os: c.os,
		kind,
		name: c.name,
		desc: c.description,
		group: groupOf(kind),
		minutes: estimateMinutes(c.ready, c.minutes),
		fromCatalog: c.ready?.source !== 'history',
		terminal: k?.terminal,
		gpu: k?.gpu,
		prefix: k?.prefix ?? prefixFor(c.id),
		unavailable: c.available ? undefined : (c.reason ?? 'Not available right now.'),
		setup: c.setup ?? 'manual',
		min: c.min ?? undefined
	};
}

/** The wizard's choices, in catalog order. */
export function choicesFrom(os: CatalogOs[] | undefined): OsChoice[] {
	return (os ?? []).map(choiceFrom);
}

/** The choice to start the wizard on: the requested one if usable, else the first usable one. */
export function firstUsable(choices: OsChoice[], wanted?: string | null): OsChoice | undefined {
	const w = wanted ? choices.find((c) => c.id === wanted && !c.unavailable) : undefined;
	return w ?? choices.find((c) => !c.unavailable);
}

/** What an admin does on the Images screen so this choice can be created. Undefined if nothing helps. */
export function fixLabel(c: Pick<OsChoice, 'name' | 'setup' | 'unavailable'>): string | undefined {
	if (!c.unavailable) return undefined;
	if (c.setup === 'build') return `Build the ${c.name} base image first`;
	if (c.setup === 'download') return `Download the ${c.name} image first`;
	return undefined;
}

/** "Ready in about 8 min" / "Ready in under a minute"; `fromCatalog` adds the busy-host caveat. */
export function readyIn(minutes: number, fromCatalog = false): string {
	return (minutes <= 1 ? 'Ready in under a minute' : `Ready in about ${minutes} min`) + (fromCatalog ? BUSY : '');
}

/** Added to estimates that come from the catalog, not from runs on this host. */
export const BUSY = ', longer on a busy host';

/** "about 20 s", "about a minute", "about 6 min", "about 1.5 h". */
export function about(seconds: number): string {
	if (seconds < 45) return `about ${Math.max(5, Math.round(seconds / 5) * 5)} s`;
	if (seconds < 90) return 'about a minute';
	const min = Math.round(seconds / 60);
	if (min < 100) return `about ${min} min`;
	return `about ${Math.round((seconds / 3600) * 2) / 2} h`;
}

/** An estimate in words, with the busy-host caveat when it is the catalog's figure. */
export function estimateText(e: Estimate | null | undefined, fallbackSeconds: number): string {
	if (!e || e.seconds <= 0) return about(fallbackSeconds) + BUSY;
	return about(e.seconds) + (e.source === 'history' ? '' : BUSY);
}

/** Whole minutes of an estimate (at least 1), or `fallback` without one. */
export function estimateMinutes(e: Estimate | null | undefined, fallback: number): number {
	return e && e.seconds > 0 ? Math.max(1, Math.round(e.seconds / 60)) : fallback;
}

/** "Windows 11" for a known variant; otherwise the family plus the raw variant id. */
export function osLabel(m: Pick<Machine, 'os' | 'os_variant'>): string {
	const k = KNOWN[m.os_variant];
	if (k) return k.name;
	const v = m.os_variant && m.os_variant !== 'unknown' ? ` (${m.os_variant})` : '';
	return `${FAMILY_NAMES[m.os] ?? m.os}${v}`;
}

/** Desktop or terminal: what "Open" shows for this machine. */
export function opensTerminal(m: Pick<Machine, 'os_variant'>): boolean {
	return !!KNOWN[m.os_variant]?.terminal;
}

/** Windows clones sign in after one automatic restart; they take minutes, not seconds. */
export function isWindows(m: Pick<Machine, 'os'>): boolean {
	return m.os === 'windows';
}

export const PRESETS: { id: Exclude<SizePreset, 'custom'>; name: string; blurb: string; recommended?: boolean }[] = [
	{ id: 'small', name: 'Small', blurb: 'Fine for a server with no desktop.' },
	{ id: 'medium', name: 'Medium', blurb: 'Right for most tests.', recommended: true },
	{ id: 'large', name: 'Large', blurb: 'Heavy apps, many users.' }
];

/**
 * What a preset is good for, worded for the system (WP-27): "a server with no desktop" is
 * only true of a server without one.
 */
export function presetBlurb(id: Exclude<SizePreset, 'custom'>, c: Pick<OsChoice, 'os' | 'name' | 'terminal'>): string {
	const server = /server/i.test(c.name);
	if (id === 'small') {
		if (c.os === 'windows') return server ? 'A few roles, light load.' : 'Light use: one app, short tests.';
		if (c.terminal) return 'Fine for a server with no desktop.';
		return 'A light desktop: a browser and a few apps.';
	}
	if (id === 'large') return c.os === 'windows' && !server ? 'Heavy apps, many users.' : 'Heavy workloads and many services.';
	return PRESETS.find((p) => p.id === id)?.blurb ?? '';
}

/**
 * A preset's resources: labd's (`GET /api/catalog` presets, one set for Windows and one for
 * everything else) when loaded, else the same numbers as `lab_core::Resources::preset`.
 */
export function presetResources(size: SizePreset, os: OsFamily, presets?: CatalogPreset[]): Resources | null {
	if (size === 'custom') return null;
	const fam: OsFamily = os === 'windows' ? 'windows' : 'linux';
	const p = presets?.find((x) => x.id === size && x.os === fam);
	if (p) return { vcpus: p.vcpus, memory_mib: p.memory_mib, disk_gib: p.disk_gib };
	const win = os === 'windows';
	switch (size) {
		case 'small':
			return { vcpus: 2, memory_mib: win ? 4096 : 2048, disk_gib: win ? 64 : 24 };
		case 'medium':
			return { vcpus: 4, memory_mib: win ? 8192 : 4096, disk_gib: win ? 80 : 40 };
		case 'large':
			return { vcpus: 8, memory_mib: 16384, disk_gib: win ? 128 : 80 };
	}
	return null;
}

/** Server limits for a custom size (labd's `resolve_resources`). */
export const CUSTOM_LIMITS = { vcpus: [1, 64], memoryGb: [0.5, 256], diskGb: [8, 4096] } as const;

const gbOf = (mib: number) => `${Math.round((mib / 1024) * 10) / 10} GB`;

/** "Windows 11 needs at least 2 vCPU, 4 GB RAM and 64 GB disk." (null when there's no minimum). */
export function minimumText(name: string, min: Resources | undefined): string | null {
	if (!min) return null;
	return `${name} needs at least ${min.vcpus} vCPU, ${gbOf(min.memory_mib)} RAM and ${min.disk_gib} GB disk.`;
}

/** Is this size below the OS's minimum (labd refuses it)? */
export function belowMinimum(r: Resources, min: Resources | undefined): boolean {
	return !!min && (r.vcpus < min.vcpus || r.memory_mib < min.memory_mib || r.disk_gib < min.disk_gib);
}
