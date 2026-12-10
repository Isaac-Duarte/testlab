// Where Testlab keeps its files (see docs/storage.md): the data folder (machine disks),
// the library (ISOs, base images) and the archive (archived machines, image backups).
// Words and warnings for the Storage section on the Team and capacity page.
import type { StorageKind } from '#lib/api/types/StorageKind.js';
import type { StorageLocation } from '#lib/api/types/StorageLocation.js';
import { sentence } from '#lib/api/errors.js';
import { meterLevel } from './capacity.js';

export const STORAGE_LABELS: Record<StorageKind, string> = {
	data: 'Data folder (VM disks)',
	library: 'Library (ISOs)',
	archive: 'Archive'
};

/** What lives there, in one sentence. */
export const STORAGE_HELP: Record<StorageKind, string> = {
	data: 'Machine disks and snapshots. Use a fast internal disk.',
	library: 'Installer ISOs, downloaded images and the base images new machines are made from.',
	archive: 'Archived machines and base image backups. A slower or USB drive is fine.'
};

const ORDER: StorageKind[] = ['data', 'library', 'archive'];

/** Data, library, archive (whatever order labd sends them in). */
export function sortStorage(list: readonly StorageLocation[]): StorageLocation[] {
	return [...list].sort((a, b) => ORDER.indexOf(a.kind) - ORDER.indexOf(b.kind));
}

/** Tags for the disk it's on: "SSD/NVMe" or "spinning disk", plus "USB". Nothing when unknown. */
export function diskTags(loc: Pick<StorageLocation, 'rotational' | 'usb'>): string[] {
	const tags: string[] = [];
	if (loc.rotational === true) tags.push('spinning disk');
	else if (loc.rotational === false) tags.push('SSD/NVMe');
	if (loc.usb) tags.push('USB');
	return tags;
}

export interface StorageUse {
	used: number;
	total: number;
	free: number;
	/** Share used, 0..1. */
	frac: number;
}

/** Bytes used, free and the share used, when the location reports its sizes. */
export function storageUse(
	loc: Pick<StorageLocation, 'total_bytes' | 'free_bytes'>
): StorageUse | null {
	if (
		loc.total_bytes === null ||
		loc.total_bytes === undefined ||
		loc.free_bytes === null ||
		loc.free_bytes === undefined ||
		loc.total_bytes <= 0
	)
		return null;
	const free = Math.max(0, Math.min(loc.free_bytes, loc.total_bytes));
	const used = loc.total_bytes - free;
	return { used, total: loc.total_bytes, free, frac: used / loc.total_bytes };
}

/** Meter colour: amber from 80 % used, red from 95 % (unified with `meterLevel`). */
export function storageLevel(frac: number): 'ok' | 'warn' | 'err' {
	return meterLevel(frac, 1);
}

/**
 * Warnings about where machines run from: the data folder on a spinning or USB disk makes
 * every machine slow (and a USB cable can be pulled). The library and archive may be slow.
 */
export function storageWarnings(
	loc: Pick<StorageLocation, 'kind' | 'rotational' | 'usb'>
): string[] {
	if (loc.kind !== 'data') return [];
	const w: string[] = [];
	if (loc.rotational)
		w.push(
			'Machine disks are on a spinning disk; all machines will be slow. Move the data folder to an SSD or NVMe drive (labctl migrate-storage).'
		);
	if (loc.usb)
		w.push(
			'Machine disks are on a USB drive: slower, and machines break if it’s unplugged. Move the data folder to an internal disk (labctl migrate-storage).'
		);
	return w;
}

const KIND_WORDS: Record<StorageKind, string> = {
	data: 'the data folder',
	library: 'the library',
	archive: 'the archive'
};

/** "Same disk as the library." when other kinds share this disk (labd's defaults all do). */
export function sharedWith(loc: Pick<StorageLocation, 'same_disk_as'>): string | null {
	if (!loc.same_disk_as.length) return null;
	return `Same disk as ${loc.same_disk_as.map((k) => KIND_WORDS[k]).join(' and ')}.`;
}

/** The archive location, if labd reports one. */
export function archiveLocation(
	list: readonly StorageLocation[] | undefined
): StorageLocation | undefined {
	return list?.find((l) => l.kind === 'archive');
}

/** Why a location can't be used and what to do, as full sentences (labd's reason has no full stop). */
export function unavailableText(loc: Pick<StorageLocation, 'reason' | 'hint'>): {
	reason: string;
	hint: string;
} {
	return {
		reason: loc.reason ? sentence(loc.reason) : 'This folder isn’t usable right now.',
		hint: loc.hint ? sentence(loc.hint) : ''
	};
}
