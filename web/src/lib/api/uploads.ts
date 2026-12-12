// Resumable fixed 64 MiB browser multipart / chunked artifact upload client (§6.4).
// Supports both:
//   - `presigned_multipart`: Direct Cloudflare R2 PUTs with `ETag` capture
//   - `chunked`: Controller-proxied `LocalFS` PATCH chunks with `X-Chunk-Sha256` & `HEAD` resume

import { errorFromResponse, getFetch, LabApiError, NETWORK_ERROR, request } from './client.js';
import type { CompletedPart } from './types/CompletedPart.js';
import type { CompleteUploadRequest } from './types/CompleteUploadRequest.js';
import type { SignPartsRequest } from './types/SignPartsRequest.js';
import type { SignPartsResponse } from './types/SignPartsResponse.js';
import type { StartUploadRequest } from './types/StartUploadRequest.js';
import type { StartUploadResponse } from './types/StartUploadResponse.js';
import { Sha256, sha256Hex } from '#lib/domain/sha256.js';

/** Default uniform part/chunk size (64 MiB, matching labd & R2 error 10048 rule). */
export const DEFAULT_PART_SIZE_BYTES = 64 * 1024 * 1024;
const SIGN_BATCH_SIZE = 16;
const MAX_PART_RETRIES = 3;

export interface UploadProgress {
	loaded: number;
	total: number;
	part: number;
	totalParts: number;
	phase: 'starting' | 'uploading' | 'completing';
}

export interface UploadArtifactOptions {
	/** API base path without `/api` prefix, e.g. `/images/uploads` or `/packs/uploads`. */
	endpoint: '/images/uploads' | '/packs/uploads';
	/** File or Blob to upload. */
	file: Blob & { name?: string };
	/** Start request metadata (`size_bytes` is filled from `file.size`). */
	start: Omit<StartUploadRequest, 'size_bytes'>;
	/** Progress callback fired before/after every 64 MiB part. */
	onProgress?: (p: UploadProgress) => void;
	/** Optional abort signal to cancel between parts/requests. */
	signal?: AbortSignal;
	/** Injectable fetch for unit tests (defaults to `globalThis.fetch`). */
	fetchImpl?: typeof fetch;
	/** Retry backoff base in ms (0 in tests). */
	retryDelayMs?: number;
}

function checkAbort(signal?: AbortSignal): void {
	if (signal?.aborted) {
		throw new DOMException('Upload cancelled', 'AbortError');
	}
}

async function sleep(ms: number, signal?: AbortSignal): Promise<void> {
	if (ms <= 0) return;
	await new Promise<void>((resolve, reject) => {
		const id = setTimeout(resolve, ms);
		signal?.addEventListener(
			'abort',
			() => {
				clearTimeout(id);
				reject(new DOMException('Upload cancelled', 'AbortError'));
			},
			{ once: true }
		);
	});
}

function parseResumeOffset(headers: Headers): number {
	const raw =
		headers.get('x-upload-offset') ??
		headers.get('upload-offset') ??
		headers.get('x-written-bytes');
	if (!raw) return 0;
	const n = Number(raw);
	return Number.isFinite(n) && n >= 0 ? Math.floor(n) : 0;
}

/**
 * Upload an ISO or pack artifact using labd's resumable 64 MiB protocol.
 * Returns the parsed JSON response from `POST {endpoint}/{upload_id}/complete`.
 */
export async function uploadArtifact<TRes = unknown>(opts: UploadArtifactOptions): Promise<TRes> {
	const {
		endpoint,
		file,
		start,
		onProgress,
		signal,
		fetchImpl = getFetch(),
		retryDelayMs = 400
	} = opts;
	const enc = encodeURIComponent;
	checkAbort(signal);

	const total = file.size;
	const totalPartsEstimate = Math.max(1, Math.ceil(total / DEFAULT_PART_SIZE_BYTES));
	onProgress?.({
		loaded: 0,
		total,
		part: 0,
		totalParts: totalPartsEstimate,
		phase: 'starting'
	});

	const session = await request<StartUploadResponse, StartUploadRequest>(
		'POST',
		endpoint,
		{
			...start,
			file_name: start.file_name ?? file.name ?? undefined,
			size_bytes: total
		},
		signal
	);

	const partSize = session.part_size_bytes > 0 ? session.part_size_bytes : DEFAULT_PART_SIZE_BYTES;
	const totalParts = Math.max(1, Math.ceil(total / partSize));
	const fullHash = new Sha256();
	const uploadId = enc(session.upload_id);

	if (session.mode === 'presigned_multipart') {
		const completed: CompletedPart[] = [];
		const signedUrls = new Map<number, string>();

		const ensureSigned = async (startPart: number) => {
			const batch: number[] = [];
			for (let p = startPart; p <= Math.min(totalParts, startPart + SIGN_BATCH_SIZE - 1); p++) {
				if (!signedUrls.has(p)) batch.push(p);
			}
			if (batch.length === 0) return;
			const res = await request<SignPartsResponse, SignPartsRequest>(
				'POST',
				`${endpoint}/${uploadId}/parts`,
				{ part_numbers: batch },
				signal
			);
			for (const entry of res.parts) {
				signedUrls.set(entry.part_number, entry.url);
			}
		};

		let loaded = 0;
		for (let partNumber = 1; partNumber <= totalParts; partNumber++) {
			checkAbort(signal);
			await ensureSigned(partNumber);
			const startByte = (partNumber - 1) * partSize;
			const endByte = Math.min(total, startByte + partSize);
			const slice = file.slice(startByte, endByte);
			const bytes = new Uint8Array(await slice.arrayBuffer());
			fullHash.update(bytes);

			onProgress?.({
				loaded,
				total,
				part: partNumber,
				totalParts,
				phase: 'uploading'
			});

			let etag: string | null = null;
			for (let attempt = 0; attempt <= MAX_PART_RETRIES; attempt++) {
				checkAbort(signal);
				if (attempt > 0) {
					// Re-sign in case the 15-minute presigned URL expired mid-transfer.
					signedUrls.delete(partNumber);
					await sleep(retryDelayMs * 2 ** (attempt - 1), signal);
					await ensureSigned(partNumber);
				}
				const url = signedUrls.get(partNumber);
				if (!url) {
					throw new LabApiError(500, {
						code: 'upload_sign_missing',
						message: `Missing upload URL for part ${partNumber}`,
						hint: 'Retry the upload.'
					});
				}
				let res: Response;
				try {
					res = await fetchImpl(url, {
						method: 'PUT',
						credentials: 'omit',
						headers: { 'content-type': 'application/octet-stream' },
						body: bytes,
						signal
					});
				} catch (e) {
					if (e instanceof DOMException && e.name === 'AbortError') throw e;
					if (attempt === MAX_PART_RETRIES) throw new LabApiError(0, { ...NETWORK_ERROR });
					continue;
				}
				if (!res.ok) {
					if (
						(res.status >= 500 || res.status === 403 || res.status === 429) &&
						attempt < MAX_PART_RETRIES
					) {
						continue;
					}
					throw new LabApiError(res.status, {
						code: 'upload_part_failed',
						message: `Uploading part ${partNumber} of ${totalParts} failed (HTTP ${res.status})`,
						hint: 'Check object storage connectivity and CORS settings, then retry.'
					});
				}
				etag = res.headers.get('etag');
				if (!etag) {
					throw new LabApiError(500, {
						code: 'missing_etag',
						message: 'Storage response omitted the ETag header',
						hint: 'Ensure bucket CORS ExposeHeaders includes "ETag".'
					});
				}
				break;
			}

			completed.push({ part_number: partNumber, etag: etag! });
			loaded = endByte;
			onProgress?.({
				loaded,
				total,
				part: partNumber,
				totalParts,
				phase: 'uploading'
			});
		}

		onProgress?.({ loaded: total, total, part: totalParts, totalParts, phase: 'completing' });
		return request<TRes, CompleteUploadRequest>(
			'POST',
			`${endpoint}/${uploadId}/complete`,
			{ sha256: fullHash.digestHex(), parts: completed },
			signal
		);
	}

	// Fallback path: LocalFS resumable chunked PATCH upload
	let serverOffset = 0;
	for (let partNumber = 1; partNumber <= totalParts; partNumber++) {
		checkAbort(signal);
		const startByte = (partNumber - 1) * partSize;
		const endByte = Math.min(total, startByte + partSize);
		const slice = file.slice(startByte, endByte);
		const bytes = new Uint8Array(await slice.arrayBuffer());
		fullHash.update(bytes);

		if (endByte <= serverOffset) {
			onProgress?.({ loaded: endByte, total, part: partNumber, totalParts, phase: 'uploading' });
			continue;
		}

		const chunkSha = sha256Hex(bytes);
		onProgress?.({
			loaded: startByte,
			total,
			part: partNumber,
			totalParts,
			phase: 'uploading'
		});

		for (let attempt = 0; attempt <= MAX_PART_RETRIES; attempt++) {
			checkAbort(signal);
			if (attempt > 0) {
				await sleep(retryDelayMs * 2 ** (attempt - 1), signal);
				// Probe server offset on retry so already-committed bytes are skipped cleanly.
				try {
					const headRes = await fetchImpl(`/api${endpoint}/${uploadId}`, {
						method: 'HEAD',
						redirect: 'manual',
						signal
					});
					if (headRes.ok) {
						serverOffset = parseResumeOffset(headRes.headers);
						if (serverOffset >= endByte) break;
					}
				} catch (e) {
					if (e instanceof DOMException && e.name === 'AbortError') throw e;
					// Continue retry attempt
				}
			}

			const sendOffset = Math.max(startByte, serverOffset);
			const payload = sendOffset > startByte ? bytes.subarray(sendOffset - startByte) : bytes;
			const payloadSha = sendOffset > startByte ? sha256Hex(payload) : chunkSha;

			let res: Response;
			try {
				res = await fetchImpl(`/api${endpoint}/${uploadId}?offset=${sendOffset}`, {
					method: 'PATCH',
					redirect: 'manual',
					headers: {
						'content-type': 'application/octet-stream',
						'x-chunk-sha256': payloadSha
					},
					body: payload,
					signal
				});
			} catch (e) {
				if (e instanceof DOMException && e.name === 'AbortError') throw e;
				if (attempt === MAX_PART_RETRIES) throw new LabApiError(0, { ...NETWORK_ERROR });
				continue;
			}
			if (!res.ok) {
				if ((res.status >= 500 || res.status === 409) && attempt < MAX_PART_RETRIES) continue;
				throw await errorFromResponse(res);
			}
			serverOffset = endByte;
			break;
		}

		onProgress?.({
			loaded: endByte,
			total,
			part: partNumber,
			totalParts,
			phase: 'uploading'
		});
	}

	onProgress?.({ loaded: total, total, part: totalParts, totalParts, phase: 'completing' });
	return request<TRes, CompleteUploadRequest>(
		'POST',
		`${endpoint}/${uploadId}/complete`,
		{ sha256: fullHash.digestHex() },
		signal
	);
}
