// The Images screen's model: for each operating system in the catalog, the checklist an
// admin works through so machines can be created from it, worked out from the image library.
//
//   download (Ubuntu Server):  1. Base image: download it (the checked cloud image is the base)
//   build (Windows 11):        1. Installer ISO: an admin adds it (a file on the host)
//                              2. Driver disc (virtio-win): download it or add a copy
//                              3. Base image: build it (an unattended install, 15-20 min)
//   build on a cloud image     1. Ubuntu Server 24.04 image: download it (build_from)
//   (Ubuntu Desktop):          2. Base image: build it (installs the desktop, ~15 min)
import type { CatalogMedia } from '#lib/api/types/CatalogMedia.js';
import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
import type { DiskBus } from '#lib/api/types/DiskBus.js';
import type { Image } from '#lib/api/types/Image.js';
import type { ImageKind } from '#lib/api/types/ImageKind.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MachineHardwareConfig } from '#lib/api/types/MachineHardwareConfig.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';

/** Where one checklist item stands. */
export type ItemState = 'ready' | 'working' | 'failed' | 'missing' | 'blocked';

export interface SetupItem {
	/** What this item is, e.g. "Installer ISO", "Base image". */
	label: string;
	/** Catalog id the file belongs to (the OS, or a supporting disc such as virtio-win). */
	catalogId: string;
	kind: ImageKind;
	state: ItemState;
	/** The library file behind it (ready, in progress or failed), if any. */
	image?: Image;
	/** Testlab can fetch it itself; otherwise an admin adds a file that's on the host. */
	downloadable: boolean;
	/** For `blocked`: what has to happen first. */
	waitingFor?: string;
}

export interface OsSetup {
	os: CatalogOs;
	items: SetupItem[];
	/** Machines can be created from it now. */
	ready: boolean;
	/** Not automated: nothing an admin can do here. */
	manual: boolean;
	/** The next thing to do, for the row's summary line. */
	next?: SetupItem;
}

/** Newest first; a ready file wins over a pending one, which wins over a failed one. */
const RANK: Record<Image['state'], number> = { ready: 0, pending: 1, failed: 2 };

/** The library file that stands for (catalog id, kind): ready, else in progress, else the latest failure. */
export function pickImage(images: Image[], catalogId: string, kind: ImageKind): Image | undefined {
	return images
		.filter((i) => i.catalog_id === catalogId && i.kind === kind)
		.sort((a, b) => RANK[a.state] - RANK[b.state] || b.created_at.localeCompare(a.created_at))[0];
}

/**
 * A failed file whose job was cancelled, not one that broke: say "Cancelled", not
 * "Didn’t work". `jobState` when the job is known; labd's error says so otherwise.
 */
export function wasCancelled(
	img: Pick<Image, 'state' | 'error'> | undefined,
	jobState?: string
): boolean {
	if (!img || img.state !== 'failed') return false;
	return jobState === 'cancelled' || /\bcancell?ed\b/i.test(img.error ?? '');
}

function stateOf(img: Image | undefined): ItemState {
	if (!img) return 'missing';
	return img.state === 'ready' ? 'ready' : img.state === 'pending' ? 'working' : 'failed';
}

function item(
	images: Image[],
	label: string,
	catalogId: string,
	kind: ImageKind,
	downloadable: boolean
): SetupItem {
	const image = pickImage(images, catalogId, kind);
	return { label, catalogId, kind, state: stateOf(image), image, downloadable };
}

/** `allOs`: the whole catalog, for entries built on another entry's image (`build_from`). */
export function osSetup(
	os: CatalogOs,
	images: Image[],
	media: CatalogMedia[],
	allOs: CatalogOs[] = []
): OsSetup {
	const items: SetupItem[] = [];
	if (os.setup === 'download') {
		items.push(item(images, 'Base image', os.id, 'golden', true));
	} else if (os.setup === 'build' && os.build_from) {
		const from = os.build_from;
		const name = allOs.find((o) => o.id === from)?.name ?? from;
		const cloud = item(images, `${name} image`, from, 'golden', true);
		const base = item(images, 'Base image', os.id, 'golden', false);
		if (base.state === 'missing' && cloud.state !== 'ready') {
			base.state = 'blocked';
			base.waitingFor = `the ${name} image`;
		}
		items.push(cloud, base);
	} else if (os.setup === 'build') {
		items.push(item(images, 'Installer ISO', os.id, 'iso', os.downloadable));
		for (const need of os.needs) {
			const m = media.find((x) => x.id === need);
			items.push(item(images, m?.name ?? need, need, 'iso', m?.downloadable ?? false));
		}
		const base = item(images, 'Base image', os.id, 'golden', false);
		const before = items.filter((i) => i.state !== 'ready');
		if (base.state === 'missing' && before.length) {
			base.state = 'blocked';
			base.waitingFor = before
				.map((i) => (i.label === 'Installer ISO' ? 'the installer ISO' : `the ${i.label}`))
				.join(' and ');
		}
		items.push(base);
	}
	const manual = os.setup === 'manual';
	const ready = os.available;
	const next = ready ? undefined : items.find((i) => i.state !== 'ready' && i.state !== 'blocked');
	return { os, items, ready, manual, next };
}

/** "Installer ISO" → "installer ISO" (keeps acronyms). */
const lc = (s: string) => s.charAt(0).toLowerCase() + s.slice(1);

/** One line under the OS name: where it stands, in plain words. */
export function setupSummary(s: OsSetup): string {
	if (s.ready) return 'Ready. Anyone can create machines from it.';
	if (s.manual) return s.os.reason ?? 'Not automated yet.';
	const working = s.items.find((i) => i.state === 'working');
	if (working)
		return working.kind === 'golden' && s.os.setup === 'build'
			? 'Building the base image…'
			: `Getting the ${lc(working.label)} ready…`;
	const failed = s.items.find((i) => i.state === 'failed');
	if (failed && wasCancelled(failed.image))
		return `The ${lc(failed.label)} was cancelled. Start it again below.`;
	if (failed) return `The ${lc(failed.label)} failed. See below, then try again.`;
	const done = s.items.filter((i) => i.state === 'ready').length;
	return `${done} of ${s.items.length} steps done.`;
}

/** True when `img` is a custom (uncataloged) ISO uploaded or registered by an admin. */
export function isCustomIso(img: Pick<Image, 'custom_iso'>): boolean {
	return !!img.custom_iso;
}

/** Suggest a clean display name from an ISO filename (`Fedora-42_x86_64.iso` -> `Fedora 42 x86 64`). */
export function suggestIsoName(fileName: string): string {
	const base = fileName
		.replace(/^.*[\\/]/, '')
		.replace(/\.(iso|img)$/i, '')
		.replace(/[_-]+/g, ' ')
		.replace(/\s+/g, ' ')
		.trim();
	return base.slice(0, 64);
}

/** OS family label in plain words (`Linux`, `Windows`, `macOS`). */
export function osFamilyLabel(os: OsFamily): string {
	return os === 'windows' ? 'Windows' : os === 'linux' ? 'Linux' : 'macOS';
}

/** Human-readable KVM hardware summary (`VirtIO disk, UEFI`, `SATA disk, UEFI + Secure Boot, TPM`). */
export function hardwareSummary(
	hw: MachineHardwareConfig | undefined,
	os: OsFamily,
	attachVirtioWin = false
): string {
	const bus: DiskBus = hw?.disk_bus ?? 'virtio';
	const secureBoot = hw?.secure_boot ?? os === 'windows';
	const tpm = hw?.tpm ?? os === 'windows';
	const parts = [
		bus === 'sata' ? 'SATA disk' : 'VirtIO disk',
		secureBoot ? 'UEFI + Secure Boot' : 'UEFI'
	];
	if (tpm) parts.push('TPM');
	if (attachVirtioWin) parts.push('VirtIO drivers');
	return parts.join(', ');
}

/** "Used by 2 machines" / "Attached to 1 machine" / "Used by 1 base image" / "Not used". */
export function usedByLine(img: Pick<Image, 'kind' | 'used_by' | 'custom_iso'>): string {
	if (!img.used_by) return 'Not used';
	if (img.custom_iso) {
		return `Attached to ${img.used_by} ${img.used_by === 1 ? 'machine' : 'machines'}`;
	}
	const what = img.kind === 'golden' ? 'machine' : 'base image';
	return `Used by ${img.used_by} ${what}${img.used_by === 1 ? '' : 's'}`;
}

/** Bytes → "6.2 GB" / "840 MB" (decimal, like file managers and download pages). */
export function fileSize(bytes: number | null | undefined): string {
	if (bytes === null || bytes === undefined) return '';
	if (bytes >= 1e9) return `${(bytes / 1e9).toFixed(1)} GB`;
	if (bytes >= 1e6) return `${Math.round(bytes / 1e6)} MB`;
	return `${Math.max(1, Math.round(bytes / 1e3))} KB`;
}

/** Why a delete would be refused, before asking the server (it re-checks). */
export function deleteBlocker(
	img: Pick<Image, 'state' | 'kind' | 'used_by' | 'name' | 'custom_iso'> & {
		used_by_names?: string[];
	}
): string | undefined {
	if (img.state === 'pending')
		return 'It’s still being downloaded, verified or built. Cancel or wait for it to finish.';
	if (img.used_by > 0) {
		// Name them: "Delete that machine first" alone leaves people searching.
		const names = img.used_by_names ?? [];
		const list = names.length
			? ` (${names.length > 5 ? `${names.slice(0, 5).join(', ')} and ${names.length - 5} more` : names.join(', ')})`
			: '';
		if (img.custom_iso) {
			return `Attached to ${img.used_by === 1 ? '1 machine' : `${img.used_by} machines`}${list}. Eject it first.`;
		}
		return img.kind === 'golden'
			? `${img.used_by === 1 ? 'A machine is' : `${img.used_by} machines are`} linked to it${list}. Delete ${img.used_by === 1 ? 'it' : 'them'} first.`
			: `${img.used_by === 1 ? 'A base image was' : `${img.used_by} base images were`} built from it${list}. Delete ${img.used_by === 1 ? 'it' : 'them'} first.`;
	}
	return undefined;
}

/** What deleting does to the file on the host. */
export function deleteEffect(img: Pick<Image, 'managed' | 'path'>): string {
	return img.managed
		? 'Testlab created this file, so it’s deleted from the host too.'
		: `Removed from Testlab only. The file stays on the host (${img.path}).`;
}

/** A host path the register form accepts: absolute, and not a folder. */
export function checkHostPath(path: string): string | undefined {
	const p = path.trim();
	if (!p) return 'Enter the full path of the file on the Testlab host.';
	if (!p.startsWith('/')) return 'Use the full path, starting with /, like /srv/iso/Win11.iso.';
	if (p.endsWith('/')) return 'That’s a folder. Enter the file’s path.';
	return undefined;
}

/** Whether a user who can manage `m` may make a base image from it (Windows or Linux created in Testlab). */
export function canMakeBaseImage(
	m: Pick<Machine, 'os' | 'os_variant' | 'imported' | 'state'> | undefined,
	canManage: boolean
): boolean {
	return (
		!!m &&
		canManage &&
		(m.os === 'windows' || m.os === 'linux') &&
		!m.imported &&
		m.os_variant !== 'imported' &&
		(m.state === 'running' || m.state === 'stopped')
	);
}

/** Fallback duration (seconds) when the catalog has no make-image estimate for this OS. */
export function defaultMakeImageSecs(os: OsFamily | undefined): number {
	return os === 'linux' ? 3 * 60 : 15 * 60;
}
