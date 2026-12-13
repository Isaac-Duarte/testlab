import { describe, expect, it } from 'vitest';
import type { CatalogMedia } from '#lib/api/types/CatalogMedia.js';
import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
import type { Image } from '#lib/api/types/Image.js';
import {
	canMakeBaseImage,
	checkHostPath,
	defaultMakeImageSecs,
	deleteBlocker,
	deleteEffect,
	fileSize,
	hardwareSummary,
	osFamilyLabel,
	osSetup,
	pickImage,
	setupSummary,
	suggestIsoName,
	usedByLine
} from './images.js';

function os(p: Partial<CatalogOs> = {}): CatalogOs {
	return {
		id: 'win11-24h2',
		os: 'windows',
		name: 'Windows 11',
		description: 'Windows 11 Pro.',
		available: false,
		reason: 'An admin needs to add the Windows 11 installer ISO and build the base image first.',
		minutes: 8,
		variant: 'Pro',
		setup: 'build',
		needs: ['virtio-win'],
		downloadable: false,
		source_page: 'https://www.microsoft.com/software-download/windows11',
		build_minutes: 20,
		ready: { seconds: 480, source: 'catalog', runs: 0 },
		build: { seconds: 1200, source: 'catalog', runs: 0 },
		snapshot: { seconds: 20, source: 'catalog', runs: 0 },
		make_image: { seconds: 900, source: 'catalog', runs: 0 },
		...p
	};
}

const MEDIA: CatalogMedia[] = [
	{
		id: 'virtio-win',
		name: 'virtio-win drivers and guest tools',
		description: '',
		downloadable: true
	}
];

let n = 0;
function img(p: Partial<Image> = {}): Image {
	n += 1;
	return {
		id: `i${n}`,
		catalog_id: 'win11-24h2',
		kind: 'iso',
		name: 'Windows 11',
		path: '/srv/iso/win.iso',
		state: 'ready',
		size_bytes: 6_400_000_000,
		sha256: null,
		managed: false,
		used_by: 0,
		used_by_names: [],
		job_id: null,
		error: null,
		created_at: `2026-12-08T10:00:0${n % 10}Z`,
		baked_packs: [],
		required_node_labels: [],
		...p
	};
}

describe('osSetup (build)', () => {
	it('on day one: the ISO and the driver disc are missing, the base image waits for both', () => {
		const s = osSetup(os(), [], MEDIA);
		expect(s.items.map((i) => [i.label, i.state])).toEqual([
			['Installer ISO', 'missing'],
			['virtio-win drivers and guest tools', 'missing'],
			['Base image', 'blocked']
		]);
		expect(s.items[2]?.waitingFor).toBe(
			'the installer ISO and the virtio-win drivers and guest tools'
		);
		expect(s.items[1]?.downloadable).toBe(true);
		expect(s.items[0]?.downloadable).toBe(false);
		expect(s.next?.label).toBe('Installer ISO');
		expect(s.ready).toBe(false);
		expect(setupSummary(s)).toBe('0 of 3 steps done.');
	});

	it('with both discs ready the base image can be built', () => {
		const s = osSetup(os(), [img(), img({ catalog_id: 'virtio-win' })], MEDIA);
		expect(s.items[2]?.state).toBe('missing');
		expect(s.next?.label).toBe('Base image');
		expect(setupSummary(s)).toBe('2 of 3 steps done.');
	});

	it('a build in progress and a finished one', () => {
		const discs = [img(), img({ catalog_id: 'virtio-win' })];
		const building = osSetup(
			os(),
			[...discs, img({ kind: 'golden', state: 'pending', job_id: 'j' })],
			MEDIA
		);
		expect(building.items[2]?.state).toBe('working');
		expect(setupSummary(building)).toBe('Building the base image…');
		const done = osSetup(
			os({ available: true, reason: undefined }),
			[...discs, img({ kind: 'golden', used_by: 2 })],
			MEDIA
		);
		expect(done.ready).toBe(true);
		expect(done.next).toBeUndefined();
		expect(setupSummary(done)).toMatch(/^Ready/);
	});
});

describe('osSetup (download, manual)', () => {
	it('a cloud image is one step: download the base image', () => {
		const ubu = os({
			id: 'ubuntu-24.04-server',
			os: 'linux',
			setup: 'download',
			needs: [],
			downloadable: true,
			name: 'Ubuntu Server 24.04'
		});
		const s = osSetup(ubu, [], MEDIA);
		expect(s.items).toHaveLength(1);
		expect(s.items[0]).toMatchObject({
			label: 'Base image',
			kind: 'golden',
			state: 'missing',
			downloadable: true
		});
		const failed = osSetup(
			ubu,
			[img({ catalog_id: ubu.id, kind: 'golden', state: 'failed', error: 'checksum mismatch' })],
			MEDIA
		);
		expect(failed.items[0]?.state).toBe('failed');
		expect(setupSummary(failed)).toMatch(/failed\. See below, then try again/);
	});

	it('a desktop built on the cloud image: download that image, then build', () => {
		const ubu = os({
			id: 'ubuntu-24.04-server',
			os: 'linux',
			setup: 'download',
			needs: [],
			downloadable: true,
			name: 'Ubuntu Server 24.04'
		});
		const desk = os({
			id: 'ubuntu-24.04-desktop',
			os: 'linux',
			setup: 'build',
			needs: [ubu.id],
			build_from: ubu.id,
			name: 'Ubuntu Desktop 24.04'
		});
		const s = osSetup(desk, [], MEDIA, [ubu, desk]);
		expect(s.items.map((i) => [i.label, i.catalogId, i.state])).toEqual([
			['Ubuntu Server 24.04 image', ubu.id, 'missing'],
			['Base image', desk.id, 'blocked']
		]);
		expect(s.items[0]?.downloadable).toBe(true);
		expect(s.items[1]?.waitingFor).toBe('the Ubuntu Server 24.04 image');
		expect(s.next?.catalogId).toBe(ubu.id);
		const half = osSetup(desk, [img({ catalog_id: ubu.id, kind: 'golden' })], MEDIA, [ubu, desk]);
		expect(half.items[1]?.state).toBe('missing');
		expect(half.next?.catalogId).toBe(desk.id);
		expect(setupSummary(half)).toBe('1 of 2 steps done.');
	});

	it('manual entries have no steps and say why', () => {
		const s = osSetup(
			os({
				setup: 'manual',
				reason: 'Not available yet: the Mac node arrives in a later release.'
			}),
			[],
			MEDIA
		);
		expect(s.items).toEqual([]);
		expect(s.manual).toBe(true);
		expect(setupSummary(s)).toMatch(/Mac node/);
	});
});

describe('library helpers', () => {
	it('picks ready over pending over failed, newest first', () => {
		const failed = img({ state: 'failed', created_at: '2026-12-09T00:00:00Z' });
		const pending = img({ state: 'pending', created_at: '2026-12-08T00:00:00Z' });
		expect(pickImage([failed, pending], 'win11-24h2', 'iso')).toBe(pending);
		const ready = img({ created_at: '2026-12-01T00:00:00Z' });
		expect(pickImage([failed, pending, ready], 'win11-24h2', 'iso')).toBe(ready);
		expect(pickImage([ready], 'win11-24h2', 'golden')).toBeUndefined();
	});

	it('says who depends on a file, and refuses deletes that would break them', () => {
		expect(usedByLine({ kind: 'golden', used_by: 0 })).toBe('Not used');
		expect(usedByLine({ kind: 'golden', used_by: 2 })).toBe('Used by 2 machines');
		expect(usedByLine({ kind: 'iso', used_by: 1 })).toBe('Used by 1 base image');
		expect(deleteBlocker(img({ kind: 'golden', used_by: 1, used_by_names: ['win-a'] }))).toBe(
			'A machine is linked to it (win-a). Delete it first.'
		);
		expect(deleteBlocker(img({ kind: 'golden', used_by: 2, used_by_names: ['a', 'b'] }))).toBe(
			'2 machines are linked to it (a, b). Delete them first.'
		);
		expect(
			deleteBlocker(
				img({ kind: 'golden', used_by: 7, used_by_names: ['a', 'b', 'c', 'd', 'e', 'f', 'g'] })
			)
		).toMatch(/\(a, b, c, d, e and 2 more\)/);
		expect(
			deleteBlocker(img({ kind: 'iso', used_by: 1, used_by_names: ['Windows 11 base image'] }))
		).toBe('A base image was built from it (Windows 11 base image). Delete it first.');
		expect(deleteBlocker(img({ state: 'pending' }))).toMatch(/still being/);
		expect(deleteBlocker(img())).toBeUndefined();
		expect(deleteEffect(img({ managed: false }))).toMatch(
			/Removed from Testlab only\. The file stays on the host \(\/srv\/iso\/win.iso\)/
		);
		expect(deleteEffect(img({ managed: true }))).toMatch(/deleted from the host/);
	});

	it('formats sizes and checks host paths', () => {
		expect(fileSize(6_400_000_000)).toBe('6.4 GB');
		expect(fileSize(612_000_000)).toBe('612 MB');
		expect(fileSize(null)).toBe('');
		expect(checkHostPath('')).toMatch(/full path/);
		expect(checkHostPath('Win11.iso')).toMatch(/starting with \//);
		expect(checkHostPath('/srv/iso/')).toMatch(/folder/);
		expect(checkHostPath(' /srv/iso/Win11.iso ')).toBeUndefined();
	});

	it('allows Make base image for managed Windows and Linux machines, not imported or macOS', () => {
		const base = {
			os: 'linux' as const,
			os_variant: 'ubuntu-24.04-server',
			imported: false,
			state: 'running' as const
		};
		expect(canMakeBaseImage(base, true)).toBe(true);
		expect(
			canMakeBaseImage({ ...base, os_variant: 'ubuntu-24.04-desktop', state: 'stopped' }, true)
		).toBe(true);
		expect(canMakeBaseImage({ ...base, os: 'windows', os_variant: 'win11-24h2' }, true)).toBe(true);
		expect(canMakeBaseImage(base, false)).toBe(false);
		expect(canMakeBaseImage({ ...base, imported: true }, true)).toBe(false);
		expect(canMakeBaseImage({ ...base, os_variant: 'imported' }, true)).toBe(false);
		expect(canMakeBaseImage({ ...base, os: 'mac_os', os_variant: 'macos-15' }, true)).toBe(false);
		expect(canMakeBaseImage({ ...base, state: 'archived' }, true)).toBe(false);
		expect(canMakeBaseImage({ ...base, state: 'creating' }, true)).toBe(false);
		expect(canMakeBaseImage(undefined, true)).toBe(false);
		expect(defaultMakeImageSecs('linux')).toBe(180);
		expect(defaultMakeImageSecs('windows')).toBe(900);
	});

	it('formats custom ISO helpers, mounted delete blockers, and hardware summaries', () => {
		expect(suggestIsoName('Fedora-Workstation-Live-x86_64-42.iso')).toBe(
			'Fedora Workstation Live x86 64 42'
		);
		expect(suggestIsoName('/srv/iso/debian_13.img')).toBe('debian 13');
		expect(osFamilyLabel('linux')).toBe('Linux');
		expect(osFamilyLabel('windows')).toBe('Windows');
		expect(osFamilyLabel('mac_os')).toBe('macOS');

		const customIso = img({
			catalog_id: 'custom',
			kind: 'iso',
			used_by: 1,
			used_by_names: ['fedora-vm'],
			custom_iso: {
				description: 'Live installer',
				os: 'linux',
				created_by: 'u1',
				created_by_login: 'ada@example.com'
			}
		});
		expect(usedByLine(customIso)).toBe('Attached to 1 machine');
		expect(deleteBlocker(customIso)).toBe('Attached to 1 machine (fedora-vm). Eject it first.');

		expect(hardwareSummary({ disk_bus: 'virtio', secure_boot: false, tpm: false }, 'linux')).toBe(
			'VirtIO disk, UEFI'
		);
		expect(
			hardwareSummary({ disk_bus: 'sata', secure_boot: true, tpm: true }, 'windows', true)
		).toBe('SATA disk, UEFI + Secure Boot, TPM, VirtIO drivers');
	});
});
