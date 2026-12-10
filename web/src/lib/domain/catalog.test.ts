import { describe, expect, it } from 'vitest';
import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
import {
	about,
	availableGroups,
	belowMinimum,
	choiceFrom,
	choicesFrom,
	estimateMinutes,
	estimateText,
	firstUsable,
	minimumText,
	osLabel,
	opensTerminal,
	presetBlurb,
	presetResources,
	readyIn
} from './catalog.js';

function entry(p: Partial<CatalogOs> = {}): CatalogOs {
	return {
		id: 'ubuntu-24.04-server',
		os: 'linux',
		name: 'Ubuntu Server 24.04',
		description: 'No desktop. Opens in a terminal.',
		available: true,
		minutes: 1,
		variant: 'LTS cloud image',
		setup: 'download',
		needs: [],
		downloadable: true,
		source_page: null,
		build_minutes: 3,
		ready: { seconds: 60, source: 'catalog', runs: 0 },
		build: null,
		snapshot: { seconds: 20, source: 'catalog', runs: 0 },
		make_image: null,
		...p
	};
}

describe('estimates', () => {
	it('uses this host’s history for "ready in", and flags the catalog’s figure', () => {
		const fromHost = choiceFrom(
			entry({ minutes: 1, ready: { seconds: 360, source: 'history', runs: 4 } })
		);
		expect(fromHost).toMatchObject({ minutes: 6, fromCatalog: false });
		expect(readyIn(fromHost.minutes, fromHost.fromCatalog)).toBe('Ready in about 6 min');
		const typical = choiceFrom(
			entry({ minutes: 8, ready: { seconds: 480, source: 'catalog', runs: 0 } })
		);
		expect(typical).toMatchObject({ minutes: 8, fromCatalog: true });
		expect(readyIn(typical.minutes, typical.fromCatalog)).toBe(
			'Ready in about 8 min, longer on a busy host'
		);
	});
	it('words durations briefly', () => {
		expect(about(20)).toBe('about 20 s');
		expect(about(3)).toBe('about 5 s');
		expect(about(60)).toBe('about a minute');
		expect(about(180)).toBe('about 3 min');
		expect(about(57 * 60)).toBe('about 57 min');
		expect(about(150 * 60)).toBe('about 2.5 h');
	});
	it('adds the busy-host caveat only to catalog figures', () => {
		expect(estimateText({ seconds: 180, source: 'history', runs: 3 }, 20)).toBe('about 3 min');
		expect(estimateText({ seconds: 20, source: 'catalog', runs: 0 }, 20)).toBe(
			'about 20 s, longer on a busy host'
		);
		expect(estimateText(null, 15 * 60)).toBe('about 15 min, longer on a busy host');
		expect(estimateMinutes({ seconds: 57 * 60, source: 'history', runs: 2 }, 15)).toBe(57);
		expect(estimateMinutes(null, 15)).toBe(15);
	});
});

describe('catalog choices', () => {
	it('takes name, description, minutes and availability from labd, and adds presentation', () => {
		const c = choiceFrom(entry());
		expect(c).toMatchObject({
			id: 'ubuntu-24.04-server',
			kind: 'linux',
			group: 'Linux',
			terminal: true,
			prefix: 'ubuntu-srv',
			minutes: 1,
			unavailable: undefined
		});
		const win = choiceFrom(
			entry({
				id: 'win11-24h2',
				os: 'windows',
				name: 'Windows 11',
				available: false,
				reason: 'An admin needs to build the Windows 11 base image first.',
				setup: 'build'
			})
		);
		expect(win).toMatchObject({
			kind: 'win',
			group: 'Windows',
			unavailable: 'An admin needs to build the Windows 11 base image first.'
		});
	});

	it('handles ids it has never seen', () => {
		const c = choiceFrom(
			entry({ id: 'debian-13', name: 'Debian 13', available: false, reason: undefined })
		);
		expect(c).toMatchObject({
			kind: 'linux',
			prefix: 'debian-13',
			unavailable: 'Not available right now.'
		});
		expect(choiceFrom(entry({ id: 'x', os: 'mac_os' })).group).toBe('Mac');
	});

	it('starts on the requested choice if usable, else the first usable one', () => {
		const list = choicesFrom([
			entry({ id: 'win11-24h2', os: 'windows', available: false }),
			entry()
		]);
		expect(firstUsable(list)?.id).toBe('ubuntu-24.04-server');
		expect(firstUsable(list, 'win11-24h2')?.id).toBe('ubuntu-24.04-server');
		expect(firstUsable(choicesFrom([entry({ available: false })]))).toBeUndefined();
		expect(choicesFrom(undefined)).toEqual([]);
	});

	it('groups only available choices and omits empty groups', () => {
		const list = choicesFrom([
			entry({ id: 'win11-24h2', os: 'windows', name: 'Windows 11', available: false }),
			entry({ id: 'ubuntu-24.04-desktop', os: 'linux', name: 'Ubuntu Desktop', available: false }),
			entry({ id: 'ubuntu-24.04-server', os: 'linux', name: 'Ubuntu Server', available: true }),
			entry({ id: 'macos-26', os: 'mac_os', name: 'macOS 26', available: false })
		]);
		expect(availableGroups(list).map((g) => [g.group, g.choices.map((c) => c.id)])).toEqual([
			['Linux', ['ubuntu-24.04-server']]
		]);
		expect(availableGroups(choicesFrom([entry({ available: false })]))).toEqual([]);
	});

	it('says how long', () => {
		expect(readyIn(1)).toBe('Ready in under a minute');
		expect(readyIn(8)).toBe('Ready in about 8 min');
	});
});

describe('machine labels', () => {
	it('names known variants and falls back to the family', () => {
		expect(osLabel({ os: 'windows', os_variant: 'win11-24h2' })).toBe('Windows 11');
		expect(osLabel({ os: 'windows', os_variant: 'win10-22h2' })).toBe('Windows 10');
		expect(osLabel({ os: 'windows', os_variant: 'winsrv-2022' })).toBe('Windows Server 2022');
		expect(osLabel({ os: 'windows', os_variant: 'winsrv-2025' })).toBe('Windows Server 2025');
		expect(osLabel({ os: 'mac_os', os_variant: 'macos-26' })).toBe('macOS 26');
		expect(osLabel({ os: 'linux', os_variant: 'debian-13' })).toBe('Linux (debian-13)');
		expect(osLabel({ os: 'linux', os_variant: 'unknown' })).toBe('Linux');
		expect(opensTerminal({ os_variant: 'ubuntu-24.04-server' })).toBe(true);
		expect(opensTerminal({ os_variant: 'win11-24h2' })).toBe(false);
	});
});

describe('presetResources', () => {
	it('uses labd’s presets when given per OS family and falls back to lab_core defaults', () => {
		const presets = [
			{ id: 'medium' as const, os: 'linux' as const, vcpus: 3, memory_mib: 3072, disk_gib: 30 },
			{ id: 'medium' as const, os: 'mac_os' as const, vcpus: 6, memory_mib: 12288, disk_gib: 64 }
		];
		expect(presetResources('medium', 'linux', presets)).toEqual({
			vcpus: 3,
			memory_mib: 3072,
			disk_gib: 30
		});
		expect(presetResources('medium', 'mac_os', presets)).toEqual({
			vcpus: 6,
			memory_mib: 12288,
			disk_gib: 64
		});
		expect(presetResources('small', 'mac_os')).toEqual({
			vcpus: 4,
			memory_mib: 8192,
			disk_gib: 50
		});
		expect(presetResources('medium', 'mac_os')).toEqual({
			vcpus: 6,
			memory_mib: 12288,
			disk_gib: 64
		});
		expect(presetResources('large', 'mac_os')).toEqual({
			vcpus: 8,
			memory_mib: 16384,
			disk_gib: 80
		});
		expect(presetResources('medium', 'windows', presets)).toEqual({
			vcpus: 4,
			memory_mib: 8192,
			disk_gib: 80
		});
		expect(presetResources('custom', 'linux', presets)).toBeNull();
	});
});

describe('minimum sizes (catalog.yaml `min`, enforced by labd)', () => {
	const min = { vcpus: 2, memory_mib: 4096, disk_gib: 64 };
	it('says the minimum in plain words', () => {
		expect(minimumText('Windows 11', min)).toBe(
			'Windows 11 needs at least 2 vCPU, 4 GB RAM and 64 GB disk.'
		);
		expect(minimumText('Ubuntu Server 24.04', { vcpus: 1, memory_mib: 1536, disk_gib: 8 })).toBe(
			'Ubuntu Server 24.04 needs at least 1 vCPU, 1.5 GB RAM and 8 GB disk.'
		);
		expect(minimumText('X', undefined)).toBeNull();
	});
	it('flags a size below any part of it', () => {
		expect(belowMinimum({ vcpus: 1, memory_mib: 512, disk_gib: 8 }, min)).toBe(true);
		expect(belowMinimum({ vcpus: 2, memory_mib: 4096, disk_gib: 63 }, min)).toBe(true);
		expect(belowMinimum(min, min)).toBe(false);
		expect(belowMinimum({ vcpus: 1, memory_mib: 512, disk_gib: 8 }, undefined)).toBe(false);
	});
	it('carries the minimum into the wizard choice', () => {
		expect(choiceFrom(entry({ min })).min).toEqual(min);
	});
});

describe('presetBlurb', () => {
	it('words the small size for the system', () => {
		expect(presetBlurb('small', { os: 'linux', name: 'Ubuntu Server 24.04', terminal: true })).toBe(
			'Fine for a server with no desktop.'
		);
		expect(presetBlurb('small', { os: 'windows', name: 'Windows 11' })).not.toMatch(/server/i);
		expect(presetBlurb('small', { os: 'windows', name: 'Windows Server 2025' })).not.toMatch(
			/no desktop/
		);
		expect(presetBlurb('small', { os: 'linux', name: 'Ubuntu Desktop 24.04' })).toMatch(/desktop/);
		expect(presetBlurb('medium', { os: 'windows', name: 'Windows 11' })).toBe(
			'Right for most tests.'
		);
	});
});
