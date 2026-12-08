// What a member can create, and how machines are named in the UI.
//
// There is no catalog endpoint yet (the image library is WP-08), so the operating systems and
// size presets live here. The presets mirror `lab_core::Resources::preset` exactly.
import type { Machine } from '#lib/api/types/Machine.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { SizePreset } from '#lib/api/types/SizePreset.js';

/** Visual family: drives the icon and its colour. */
export type OsKind = 'win' | 'linux' | 'cros' | 'mac' | 'gpu';

export interface OsChoice {
	/** Catalog id sent as `os_variant`. */
	id: string;
	os: OsFamily;
	kind: OsKind;
	name: string;
	/** What it's good for (second line on the tile). */
	desc: string;
	group: 'Windows' | 'Linux' | 'ChromeOS, graphics and Mac';
	/** Rough minutes to ready, for "Ready in about 6 min". */
	minutes: number;
	/** Opens in a terminal rather than a desktop. */
	terminal?: boolean;
	gpu?: boolean;
	/** Short prefix for suggested names, e.g. "win11". */
	prefix: string;
	/** Not offered yet, with the reason in plain words. */
	unavailable?: string;
	/** ADR-0002 #5: agent installers exist for Windows (.msi) and Linux (.deb) first. */
	agent: 'available' | 'installer-needed';
}

export const OS_CHOICES: OsChoice[] = [
	{ id: 'win11-24h2', os: 'windows', kind: 'win', name: 'Windows 11', desc: '24H2 Enterprise. Intune, GPO and app testing.', group: 'Windows', minutes: 6, prefix: 'win11', agent: 'available' },
	{ id: 'winsrv-2025', os: 'windows', kind: 'win', name: 'Windows Server 2025', desc: 'Datacenter. AD, RDS and server roles.', group: 'Windows', minutes: 8, prefix: 'winsrv', agent: 'available' },
	{ id: 'ubuntu-24.04-desktop', os: 'linux', kind: 'linux', name: 'Ubuntu Desktop 24.04', desc: 'GNOME desktop in the browser.', group: 'Linux', minutes: 4, prefix: 'ubuntu-desk', agent: 'available' },
	{ id: 'ubuntu-24.04-server', os: 'linux', kind: 'linux', name: 'Ubuntu Server 24.04', desc: 'No desktop. Opens in a terminal.', group: 'Linux', minutes: 2, prefix: 'ubuntu-srv', terminal: true, agent: 'available' },
	{ id: 'fedora-45-workstation', os: 'linux', kind: 'linux', name: 'Fedora 45 Workstation', desc: 'GNOME desktop, newest packages.', group: 'Linux', minutes: 4, prefix: 'fedora', agent: 'installer-needed' },
	{ id: 'chromeos-flex', os: 'chrome_os', kind: 'cros', name: 'ChromeOS Flex', desc: 'Managed-device and kiosk testing.', group: 'ChromeOS, graphics and Mac', minutes: 5, prefix: 'chromeos', agent: 'installer-needed' },
	{ id: 'gpu-desktop-ubuntu-24.04', os: 'linux', kind: 'gpu', name: 'GPU Linux desktop', desc: 'Linux desktop with the shared graphics card, for 3D and video tests.', group: 'ChromeOS, graphics and Mac', minutes: 2, prefix: 'gpu-desktop', gpu: true, agent: 'available' },
	{ id: 'macos-15', os: 'mac_os', kind: 'mac', name: 'macOS 15', desc: 'Runs on the Mac node, 2 at a time.', group: 'ChromeOS, graphics and Mac', minutes: 10, prefix: 'macos', agent: 'installer-needed', unavailable: 'Not available yet: the Mac node arrives in a later release.' }
];

export const OS_GROUPS = ['Windows', 'Linux', 'ChromeOS, graphics and Mac'] as const;

const FAMILY_NAMES: Record<OsFamily, string> = {
	windows: 'Windows',
	linux: 'Linux',
	chrome_os: 'ChromeOS',
	mac_os: 'macOS'
};

export function osChoice(variant: string): OsChoice | undefined {
	return OS_CHOICES.find((o) => o.id === variant);
}

export function kindOf(os: OsFamily, gpu = false): OsKind {
	if (gpu && os === 'linux') return 'gpu';
	return os === 'windows' ? 'win' : os === 'linux' ? 'linux' : os === 'chrome_os' ? 'cros' : 'mac';
}

/** "Windows 11 24H2" for a known variant; otherwise the family plus the raw variant id. */
export function osLabel(m: Pick<Machine, 'os' | 'os_variant'>): string {
	const c = osChoice(m.os_variant);
	if (c) return c.id === 'win11-24h2' ? 'Windows 11 24H2' : c.name;
	const v = m.os_variant && m.os_variant !== 'unknown' ? ` (${m.os_variant})` : '';
	return `${FAMILY_NAMES[m.os] ?? m.os}${v}`;
}

/** Desktop or terminal: what "Open" shows for this machine. */
export function opensTerminal(m: Pick<Machine, 'os_variant'>): boolean {
	return !!osChoice(m.os_variant)?.terminal;
}

export const PRESETS: { id: Exclude<SizePreset, 'custom'>; name: string; blurb: string; recommended?: boolean }[] = [
	{ id: 'small', name: 'Small', blurb: 'Fine for a server with no desktop.' },
	{ id: 'medium', name: 'Medium', blurb: 'Right for most tests.', recommended: true },
	{ id: 'large', name: 'Large', blurb: 'Heavy apps, many users.' }
];

/** Mirrors `lab_core::Resources::preset` (Windows gets more RAM and disk). */
export function presetResources(size: SizePreset, os: OsFamily): Resources | null {
	const win = os === 'windows';
	switch (size) {
		case 'small':
			return { vcpus: 2, memory_mib: win ? 4096 : 2048, disk_gib: win ? 64 : 24 };
		case 'medium':
			return { vcpus: 4, memory_mib: win ? 8192 : 4096, disk_gib: win ? 80 : 40 };
		case 'large':
			return { vcpus: 8, memory_mib: 16384, disk_gib: win ? 128 : 80 };
		default:
			return null;
	}
}

/** Server limits for a custom size (labd's `resolve_resources`). */
export const CUSTOM_LIMITS = { vcpus: [1, 64], memoryGb: [0.5, 256], diskGb: [8, 4096] } as const;
