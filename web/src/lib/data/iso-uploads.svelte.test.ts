import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { LabApiError } from '#lib/api/client.js';
import type { UploadArtifactOptions, UploadProgress } from '#lib/api/uploads.js';
import { isoUploads, uploadPhaseLabel, uploadProgressRatio } from './iso-uploads.svelte.js';
import { keys, queryClient } from './query.js';
import { toasts } from './toasts.svelte.js';

function makeFile(name: string, bytes = 1024): Blob & { name: string } {
	const blob = new Blob([new Uint8Array(bytes)]) as Blob & { name: string };
	blob.name = name;
	return blob;
}

interface DeferredUpload {
	opts: UploadArtifactOptions;
	resolve: (val?: unknown) => void;
	reject: (err: unknown) => void;
}

function createMockUploader() {
	const calls: DeferredUpload[] = [];
	const uploader = vi.fn((opts: UploadArtifactOptions) => {
		return new Promise<unknown>((resolve, reject) => {
			calls.push({ opts, resolve, reject });
			opts.signal?.addEventListener(
				'abort',
				() => reject(new DOMException('Upload cancelled', 'AbortError')),
				{ once: true }
			);
		});
	});
	return { uploader, calls };
}

function clearToasts() {
	for (const t of [...toasts.list]) toasts.dismiss(t.id);
}

let listeners: Record<string, ((e: unknown) => void)[]>;
let addEventListenerMock: ReturnType<typeof vi.fn>;
let removeEventListenerMock: ReturnType<typeof vi.fn>;

beforeEach(() => {
	listeners = {};
	addEventListenerMock = vi.fn((event: string, fn: (e: unknown) => void) => {
		(listeners[event] ??= []).push(fn);
	});
	removeEventListenerMock = vi.fn((event: string, fn: (e: unknown) => void) => {
		listeners[event] = (listeners[event] ?? []).filter((f) => f !== fn);
	});
	vi.stubGlobal('window', {
		addEventListener: addEventListenerMock,
		removeEventListener: removeEventListenerMock
	});
	isoUploads.reset();
	clearToasts();
});

afterEach(() => {
	isoUploads.reset();
	clearToasts();
	vi.restoreAllMocks();
	vi.unstubAllGlobals();
});

describe('isoUploads store', () => {
	it('tracks live progress, clears on success, shows toast, and refreshes images + catalog', async () => {
		const invalidateSpy = vi.spyOn(queryClient, 'invalidateQueries').mockResolvedValue(undefined);
		const { uploader, calls } = createMockUploader();
		const file = makeFile('Win11_24H2.iso', 4096);

		const done = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file,
			uploader: uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact
		});

		expect(calls).toHaveLength(1);
		expect(calls[0]?.opts.endpoint).toBe('/images/uploads');
		expect(calls[0]?.opts.start).toEqual({
			purpose: 'iso',
			catalog_id: 'win11-24h2',
			file_name: 'Win11_24H2.iso'
		});

		const entry = isoUploads.get('win11-24h2');
		expect(entry).toMatchObject({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			fileName: 'Win11_24H2.iso',
			sizeBytes: 4096,
			progress: null,
			error: null,
			status: 'uploading'
		});
		expect(entry?.abort).toBeInstanceOf(AbortController);
		expect(isoUploads.activeCount).toBe(1);

		const progress: UploadProgress = {
			loaded: 2048,
			total: 4096,
			part: 1,
			totalParts: 2,
			phase: 'uploading'
		};
		calls[0]?.opts.onProgress?.(progress);
		expect(isoUploads.get('win11-24h2')?.progress).toEqual(progress);

		calls[0]?.resolve({ id: 'img-1' });
		await expect(done).resolves.toBe(true);

		expect(isoUploads.get('win11-24h2')).toBeUndefined();
		expect(isoUploads.activeCount).toBe(0);
		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({
			kind: 'success',
			title: 'Uploaded Win11_24H2.iso'
		});
		expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: keys.images });
		expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: keys.catalog });
	});

	it('prevents duplicate concurrent uploads for the same catalogId while allowing different catalogIds', async () => {
		const { uploader, calls } = createMockUploader();
		const uploadFn = uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact;

		const first = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11.iso'),
			uploader: uploadFn
		});
		const duplicate = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11-other.iso'),
			uploader: uploadFn
		});

		await expect(duplicate).resolves.toBe(false);
		expect(calls).toHaveLength(1);
		expect(isoUploads.get('win11-24h2')?.fileName).toBe('Win11.iso');

		const second = isoUploads.start({
			catalogId: 'virtio-win',
			name: 'Driver disc',
			file: makeFile('virtio-win.iso'),
			uploader: uploadFn
		});
		expect(calls).toHaveLength(2);
		expect(isoUploads.activeCount).toBe(2);

		calls[0]?.resolve();
		calls[1]?.resolve();
		await expect(first).resolves.toBe(true);
		await expect(second).resolves.toBe(true);
	});

	it('keeps error state and shows error toast on non-abort failure, and allows retry or clearError', async () => {
		const { uploader, calls } = createMockUploader();
		const uploadFn = uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact;

		const failed = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11.iso'),
			uploader: uploadFn
		});

		const apiErr = new LabApiError(500, {
			code: 'internal',
			message: 'storage write failed',
			hint: 'Check disk space'
		});
		calls[0]?.reject(apiErr);
		await expect(failed).resolves.toBe(false);

		expect(isoUploads.activeCount).toBe(0);
		expect(isoUploads.get('win11-24h2')).toMatchObject({
			status: 'error',
			error: apiErr
		});
		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({
			kind: 'error',
			title: 'Couldn’t upload Windows 11 installer ISO',
			body: 'Storage write failed.',
			hint: 'Check disk space.'
		});

		// clearError clears errored entry.
		isoUploads.clearError('win11-24h2');
		expect(isoUploads.get('win11-24h2')).toBeUndefined();

		// Retry after error replaces errored entry without needing clearError first.
		const failed2 = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11.iso'),
			uploader: uploadFn
		});
		calls[1]?.reject(new Error('network blip'));
		await expect(failed2).resolves.toBe(false);
		expect(isoUploads.get('win11-24h2')?.status).toBe('error');

		const retried = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11-v2.iso'),
			uploader: uploadFn
		});
		expect(isoUploads.get('win11-24h2')?.status).toBe('uploading');
		calls[2]?.resolve();
		await expect(retried).resolves.toBe(true);
		expect(isoUploads.get('win11-24h2')).toBeUndefined();
	});

	it('cleans up silently on cancel() and on direct AbortController.abort()', async () => {
		const { uploader, calls } = createMockUploader();
		const uploadFn = uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact;

		const p1 = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11.iso'),
			uploader: uploadFn
		});
		expect(isoUploads.cancel('win11-24h2')).toBe(true);
		expect(isoUploads.cancel('win11-24h2')).toBe(false);
		expect(isoUploads.get('win11-24h2')).toBeUndefined();
		expect(calls[0]?.opts.signal?.aborted).toBe(true);
		await expect(p1).resolves.toBe(false);
		expect(toasts.list).toHaveLength(0);

		// Direct abort on the entry's AbortController also cleans up silently.
		const p2 = isoUploads.start({
			catalogId: 'virtio-win',
			name: 'Driver disc',
			file: makeFile('virtio-win.iso'),
			uploader: uploadFn
		});
		isoUploads.get('virtio-win')?.abort.abort();
		await expect(p2).resolves.toBe(false);
		expect(isoUploads.get('virtio-win')).toBeUndefined();
		expect(toasts.list).toHaveLength(0);
	});

	it('registers a window beforeunload guard while at least one upload is active and removes it when done', async () => {
		const { uploader, calls } = createMockUploader();
		const uploadFn = uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact;

		const p1 = isoUploads.start({
			catalogId: 'win11-24h2',
			name: 'Windows 11 installer ISO',
			file: makeFile('Win11.iso'),
			uploader: uploadFn
		});
		expect(addEventListenerMock).toHaveBeenCalledTimes(1);
		expect(addEventListenerMock).toHaveBeenCalledWith('beforeunload', expect.any(Function));

		// Starting a second upload does not double-bind beforeunload.
		const p2 = isoUploads.start({
			catalogId: 'virtio-win',
			name: 'Driver disc',
			file: makeFile('virtio.iso'),
			uploader: uploadFn
		});
		expect(addEventListenerMock).toHaveBeenCalledTimes(1);

		// Firing beforeunload calls preventDefault and sets returnValue.
		const ev = { preventDefault: vi.fn(), returnValue: undefined as unknown };
		for (const fn of listeners['beforeunload'] ?? []) fn(ev);
		expect(ev.preventDefault).toHaveBeenCalledOnce();
		expect(ev.returnValue).toBe('');

		// Finishing the first upload keeps the listener while the second is still running.
		calls[0]?.resolve();
		await p1;
		expect(removeEventListenerMock).not.toHaveBeenCalled();

		// Cancelling the second upload removes the listener.
		isoUploads.cancel('virtio-win');
		await p2;
		expect(removeEventListenerMock).toHaveBeenCalledTimes(1);
		expect(removeEventListenerMock).toHaveBeenCalledWith('beforeunload', expect.any(Function));
	});

	it('formats uploadPhaseLabel and uploadProgressRatio cleanly', () => {
		expect(uploadPhaseLabel(null)).toBe('Starting upload session…');
		expect(
			uploadPhaseLabel({ loaded: 0, total: 100, part: 0, totalParts: 2, phase: 'starting' })
		).toBe('Starting upload session…');
		expect(
			uploadPhaseLabel({ loaded: 50, total: 100, part: 1, totalParts: 2, phase: 'uploading' })
		).toBe('Uploading part 1 of 2');
		expect(
			uploadPhaseLabel({ loaded: 100, total: 100, part: 2, totalParts: 2, phase: 'completing' })
		).toBe('Verifying checksum and finalizing…');

		expect(uploadProgressRatio(null)).toBeNull();
		expect(
			uploadProgressRatio({ loaded: 0, total: 100, part: 0, totalParts: 2, phase: 'starting' })
		).toBeNull();
		expect(
			uploadProgressRatio({ loaded: 50, total: 100, part: 1, totalParts: 2, phase: 'uploading' })
		).toBe(0.5);
		expect(
			uploadProgressRatio({ loaded: 100, total: 100, part: 2, totalParts: 2, phase: 'completing' })
		).toBeNull();
	});

	it('supports custom ISO uploads without catalogId and exposes them via customEntries', async () => {
		const { uploader, calls } = createMockUploader();
		const uploadFn = uploader as unknown as typeof import('#lib/api/uploads.js').uploadArtifact;

		const done = isoUploads.start({
			name: 'Fedora 42',
			os: 'linux',
			description: 'Workstation live',
			file: makeFile('Fedora-42.iso', 2048),
			uploader: uploadFn
		});

		expect(calls).toHaveLength(1);
		expect(calls[0]?.opts.start).toEqual({
			purpose: 'iso',
			name: 'Fedora 42',
			os: 'linux',
			description: 'Workstation live',
			file_name: 'Fedora-42.iso'
		});
		expect(isoUploads.customEntries).toHaveLength(1);
		expect(isoUploads.customEntries[0]).toMatchObject({
			custom: true,
			name: 'Fedora 42',
			os: 'linux',
			status: 'uploading'
		});

		calls[0]?.resolve({ id: 'iso-1' });
		await expect(done).resolves.toBe(true);
		expect(isoUploads.customEntries).toHaveLength(0);
		expect(toasts.list[0]).toMatchObject({
			kind: 'success',
			title: 'Uploaded Fedora 42'
		});
	});
});
