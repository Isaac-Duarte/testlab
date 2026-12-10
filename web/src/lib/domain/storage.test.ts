import { describe, expect, it } from 'vitest';
import { storage } from '#lib/test-fixtures.js';
import { diskSize } from './format.js';
import {
	archiveLocation,
	diskTags,
	sharedWith,
	sortStorage,
	STORAGE_LABELS,
	storageLevel,
	storageUse,
	storageWarnings,
	unavailableText
} from './storage.js';

const GiB = 1024 ** 3;

describe('storage locations', () => {
	it('labels the three kinds in plain words', () => {
		expect(STORAGE_LABELS).toEqual({
			data: 'Data folder (VM disks)',
			library: 'Library (ISOs)',
			archive: 'Archive'
		});
	});

	it('lists data, library, archive in that order whatever labd sends', () => {
		const list = [
			storage({ kind: 'archive' }),
			storage({ kind: 'data' }),
			storage({ kind: 'library' })
		];
		expect(sortStorage(list).map((l) => l.kind)).toEqual(['data', 'library', 'archive']);
		expect(list[0]?.kind).toBe('archive'); // not sorted in place
	});

	it('tags the disk: SSD/NVMe or spinning, plus USB; nothing when unknown', () => {
		expect(diskTags({ rotational: false, usb: false })).toEqual(['SSD/NVMe']);
		expect(diskTags({ rotational: true, usb: true })).toEqual(['spinning disk', 'USB']);
		expect(diskTags({ rotational: null, usb: null })).toEqual([]);
	});

	it('works out free of total, and nothing for an unavailable location', () => {
		const u = storageUse(storage({ total_bytes: 1000 * GiB, free_bytes: 250 * GiB }));
		expect(u).toEqual({ used: 750 * GiB, total: 1000 * GiB, free: 250 * GiB, frac: 0.75 });
		expect(
			storageUse(storage({ available: false, total_bytes: null, free_bytes: null }))
		).toBeNull();
		expect(storageLevel(0.5)).toBe('ok');
		expect(storageLevel(0.79)).toBe('ok');
		expect(storageLevel(0.8)).toBe('warn');
		expect(storageLevel(0.9)).toBe('warn');
		expect(storageLevel(0.95)).toBe('err');
		expect(storageLevel(0.97)).toBe('err');
	});

	it('warns when machine disks are on a spinning or USB disk, not for the archive', () => {
		expect(storageWarnings(storage({ kind: 'data' }))).toEqual([]);
		const w = storageWarnings(storage({ kind: 'data', rotational: true, usb: true }));
		expect(w).toHaveLength(2);
		expect(w[0]).toContain('spinning disk');
		expect(w[1]).toContain('USB drive');
		expect(storageWarnings(storage({ kind: 'archive', rotational: true, usb: true }))).toEqual([]);
	});

	it('says which locations share a disk, and finds the archive', () => {
		expect(sharedWith(storage({ same_disk_as: ['library', 'archive'] }))).toBe(
			'Same disk as the library and the archive.'
		);
		expect(sharedWith(storage())).toBeNull();
		const arch = storage({
			kind: 'archive',
			available: false,
			reason: 'The archive drive isn’t connected'
		});
		expect(archiveLocation([storage(), arch])).toBe(arch);
		expect(archiveLocation(undefined)).toBeUndefined();
	});

	it('turns labd’s reason and hint into full sentences for the warning', () => {
		const off = storage({
			kind: 'archive',
			available: false,
			reason: 'the drive at /srv/labstore isn’t connected',
			hint: 'Plug it in, then mount it'
		});
		expect(unavailableText(off)).toEqual({
			reason: 'The drive at /srv/labstore isn’t connected.',
			hint: 'Plug it in, then mount it.'
		});
		expect(unavailableText(storage({ reason: null, hint: null }))).toEqual({
			reason: 'This folder isn’t usable right now.',
			hint: ''
		});
	});

	it('formats disk sizes in GB and TB', () => {
		expect(diskSize(12 * GiB)).toBe('12 GB');
		expect(diskSize(1.5 * GiB)).toBe('1.5 GB');
		expect(diskSize(1.8 * 1024 * GiB)).toBe('1.8 TB');
		expect(diskSize(300 * 1024 ** 2)).toBe('300 MB');
		expect(diskSize(8192)).toBe('under 1 MB');
	});
});
