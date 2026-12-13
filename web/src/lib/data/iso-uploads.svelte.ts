// Module-level store for background browser ISO uploads (`/api/images/uploads/*`).
// Decouples upload execution from UploadIsoDialog mount state so closing the modal or
// navigating away from /images lets an in-flight upload continue uninterrupted.
import { toUiError } from '#lib/api/errors.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import { uploadArtifact, type UploadProgress } from '#lib/api/uploads.js';
import { refresh } from './actions.js';
import { keys } from './query.js';
import { toasts } from './toasts.svelte.js';

export type IsoUploadStatus = 'uploading' | 'error';

export interface IsoUpload {
	/** Store key: catalog ID for catalog ISOs, or `custom:<id>` for custom ISOs. */
	key: string;
	catalogId: string;
	/** True when uploading a custom (uncataloged) ISO. */
	custom: boolean;
	os?: OsFamily;
	description?: string;
	name: string;
	fileName: string;
	sizeBytes: number;
	progress: UploadProgress | null;
	error: unknown;
	status: IsoUploadStatus;
	abort: AbortController;
	startedAt: number;
}

export interface StartIsoUploadOptions {
	/** Catalog entry ID for catalog ISOs. Omit for custom ISO uploads. */
	catalogId?: string;
	/** Optional explicit store key (defaults to `catalogId`, or generated `custom:<n>`). */
	key?: string;
	/** Target OS family (`linux` | `windows`), required for custom ISOs. */
	os?: OsFamily;
	/** Optional description for custom ISOs. */
	description?: string;
	name: string;
	file: Blob & { name?: string };
	/** Injectable upload implementation for unit tests (defaults to `uploadArtifact`). */
	uploader?: typeof uploadArtifact;
}

/** Human-readable phase text for an ISO upload progress snapshot. */
export function uploadPhaseLabel(progress: UploadProgress | null): string {
	if (!progress || progress.phase === 'starting') return 'Starting upload session…';
	if (progress.phase === 'completing') return 'Verifying checksum and finalizing…';
	return `Uploading part ${progress.part} of ${progress.totalParts}`;
}

/** Progress ratio in 0..1 while streaming parts, or null when indeterminate. */
export function uploadProgressRatio(progress: UploadProgress | null): number | null {
	if (!progress || progress.phase !== 'uploading' || progress.total <= 0) return null;
	return progress.loaded / progress.total;
}

function isAbortError(err: unknown, signal: AbortSignal): boolean {
	if (signal.aborted) return true;
	if (err instanceof DOMException && err.name === 'AbortError') return true;
	return err instanceof Error && err.name === 'AbortError';
}

class IsoUploads {
	byCatalogId = $state<Record<string, IsoUpload>>({});
	#customSeq = 0;

	#beforeUnloadBound = false;
	#onBeforeUnload = (e: BeforeUnloadEvent) => {
		if (this.active.length === 0) return;
		e.preventDefault();
		e.returnValue = '';
	};

	/** Actively running ISO uploads, oldest first. */
	get active(): IsoUpload[] {
		return Object.values(this.byCatalogId)
			.filter((u) => u.status === 'uploading')
			.sort((a, b) => a.startedAt - b.startedAt);
	}

	/** Custom ISO uploads (active or errored), newest first. */
	get customEntries(): IsoUpload[] {
		return Object.values(this.byCatalogId)
			.filter((u) => u.custom)
			.sort((a, b) => b.startedAt - a.startedAt);
	}

	/** Number of actively running ISO uploads. */
	get activeCount(): number {
		return this.active.length;
	}

	/** Current upload (active or errored) for a catalog item or custom upload key, if any. */
	get(key: string): IsoUpload | undefined {
		return this.byCatalogId[key];
	}

	/**
	 * Start a background ISO upload (catalog or custom).
	 * Returns `false` immediately if an upload with the same key is already running.
	 */
	async start(opts: StartIsoUploadOptions): Promise<boolean> {
		const { catalogId, os, description, name, file, uploader = uploadArtifact } = opts;
		const custom = !catalogId;
		const key = opts.key ?? (catalogId || `custom:${++this.#customSeq}`);
		if (this.byCatalogId[key]?.status === 'uploading') return false;

		const abort = new AbortController();
		const fileName = file.name || `${catalogId ?? 'custom'}.iso`;
		this.byCatalogId[key] = {
			key,
			catalogId: catalogId ?? 'custom',
			custom,
			os,
			description,
			name,
			fileName,
			sizeBytes: file.size,
			progress: null,
			error: null,
			status: 'uploading',
			abort,
			startedAt: Date.now()
		};
		this.#syncBeforeUnload();

		try {
			await uploader({
				endpoint: '/images/uploads',
				file,
				start: custom
					? {
							purpose: 'iso',
							name: name.trim(),
							...(os ? { os } : {}),
							...(description?.trim() ? { description: description.trim() } : {}),
							file_name: fileName
						}
					: {
							purpose: 'iso',
							catalog_id: catalogId,
							file_name: fileName
						},
				onProgress: (p) => {
					const cur = this.byCatalogId[key];
					if (cur && cur.abort === abort && cur.status === 'uploading') {
						cur.progress = p;
					}
				},
				signal: abort.signal
			});
			if (abort.signal.aborted || this.byCatalogId[key]?.abort !== abort) {
				return false;
			}
			delete this.byCatalogId[key];
			toasts.success(`Uploaded ${custom ? name : fileName}`);
			void refresh(keys.images);
			void refresh(keys.catalog);
			return true;
		} catch (err) {
			if (isAbortError(err, abort.signal)) {
				if (this.byCatalogId[key]?.abort === abort) {
					delete this.byCatalogId[key];
				}
				return false;
			}
			const cur = this.byCatalogId[key];
			if (cur?.abort === abort) {
				cur.status = 'error';
				cur.error = err;
			}
			const e = toUiError(err, `Couldn’t upload ${name}`);
			toasts.error(e.title, e.detail, e.hint);
			return false;
		} finally {
			this.#syncBeforeUnload();
		}
	}

	/** Cancel an in-flight upload by key and clean up its entry. */
	cancel(key: string): boolean {
		const cur = this.byCatalogId[key];
		if (!cur || cur.status !== 'uploading') return false;
		const { abort } = cur;
		delete this.byCatalogId[key];
		this.#syncBeforeUnload();
		abort.abort();
		return true;
	}

	/** Clear a stored error entry without touching an active upload. */
	clearError(key: string): void {
		if (this.byCatalogId[key]?.status === 'error') {
			delete this.byCatalogId[key];
		}
	}

	/** Cancel all active uploads and reset state (primarily for tests). */
	reset(): void {
		for (const entry of Object.values(this.byCatalogId)) {
			if (entry.status === 'uploading') entry.abort.abort();
		}
		for (const id of Object.keys(this.byCatalogId)) {
			delete this.byCatalogId[id];
		}
		this.#customSeq = 0;
		this.#syncBeforeUnload();
	}

	#syncBeforeUnload(): void {
		if (typeof window === 'undefined') return;
		const hasActive = this.active.length > 0;
		if (hasActive && !this.#beforeUnloadBound) {
			window.addEventListener('beforeunload', this.#onBeforeUnload);
			this.#beforeUnloadBound = true;
		} else if (!hasActive && this.#beforeUnloadBound) {
			window.removeEventListener('beforeunload', this.#onBeforeUnload);
			this.#beforeUnloadBound = false;
		}
	}
}

export const isoUploads = new IsoUploads();
