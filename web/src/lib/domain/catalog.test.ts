import { describe, expect, it } from 'vitest';
import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
import { choiceFrom, choicesFrom, firstUsable, fixLabel, osLabel, opensTerminal, presetResources, readyIn } from './catalog.js';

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
		...p
	};
}

describe('catalog choices', () => {
	it('takes name, description, minutes and availability from labd, and adds presentation', () => {
		const c = choiceFrom(entry());
		expect(c).toMatchObject({ id: 'ubuntu-24.04-server', kind: 'linux', group: 'Linux', terminal: true, prefix: 'ubuntu-srv', minutes: 1, unavailable: undefined });
		const win = choiceFrom(entry({ id: 'win11-24h2', os: 'windows', name: 'Windows 11', available: false, reason: 'An admin needs to build the Windows 11 base image first.', setup: 'build' }));
		expect(win).toMatchObject({ kind: 'win', group: 'Windows', unavailable: 'An admin needs to build the Windows 11 base image first.' });
	});

	it('handles ids it has never seen', () => {
		const c = choiceFrom(entry({ id: 'debian-13', name: 'Debian 13', available: false, reason: undefined }));
		expect(c).toMatchObject({ kind: 'linux', prefix: 'debian-13', unavailable: 'Not available right now.' });
		expect(choiceFrom(entry({ id: 'x', os: 'chrome_os' })).group).toBe('ChromeOS, graphics and Mac');
	});

	it('starts on the requested choice if usable, else the first usable one', () => {
		const list = choicesFrom([entry({ id: 'win11-24h2', os: 'windows', available: false }), entry()]);
		expect(firstUsable(list)?.id).toBe('ubuntu-24.04-server');
		expect(firstUsable(list, 'win11-24h2')?.id).toBe('ubuntu-24.04-server');
		expect(firstUsable(choicesFrom([entry({ available: false })]))).toBeUndefined();
		expect(choicesFrom(undefined)).toEqual([]);
	});

	it('tells admins what to fix', () => {
		const off = { unavailable: 'x' };
		expect(fixLabel({ ...off, name: 'Windows 11', setup: 'build' })).toBe('Build the Windows 11 base image first');
		expect(fixLabel({ ...off, name: 'Ubuntu Server 24.04', setup: 'download' })).toBe('Download the Ubuntu Server 24.04 image first');
		expect(fixLabel({ ...off, name: 'macOS 15', setup: 'manual' })).toBeUndefined();
		expect(fixLabel({ name: 'Windows 11', setup: 'build' })).toBeUndefined();
	});

	it('says how long', () => {
		expect(readyIn(1)).toBe('Ready in under a minute');
		expect(readyIn(8)).toBe('Ready in about 8 min');
	});
});

describe('machine labels', () => {
	it('names known variants and falls back to the family', () => {
		expect(osLabel({ os: 'windows', os_variant: 'win11-24h2' })).toBe('Windows 11');
		expect(osLabel({ os: 'linux', os_variant: 'debian-13' })).toBe('Linux (debian-13)');
		expect(osLabel({ os: 'linux', os_variant: 'unknown' })).toBe('Linux');
		expect(opensTerminal({ os_variant: 'ubuntu-24.04-server' })).toBe(true);
		expect(opensTerminal({ os_variant: 'win11-24h2' })).toBe(false);
	});
});

describe('presetResources', () => {
	it('uses labd’s presets when given, Windows vs everything else', () => {
		const presets = [{ id: 'medium' as const, os: 'linux' as const, vcpus: 3, memory_mib: 3072, disk_gib: 30 }];
		expect(presetResources('medium', 'chrome_os', presets)).toEqual({ vcpus: 3, memory_mib: 3072, disk_gib: 30 });
		expect(presetResources('medium', 'windows', presets)).toEqual({ vcpus: 4, memory_mib: 8192, disk_gib: 80 });
		expect(presetResources('custom', 'linux', presets)).toBeNull();
	});
});
