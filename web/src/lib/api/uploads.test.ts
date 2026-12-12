import { afterEach, describe, expect, it } from 'vitest';
import { setFetch } from './client.js';
import { uploadArtifact, type UploadProgress } from './uploads.js';
import { sha256Hex } from '#lib/domain/sha256.js';

function jsonRes(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), {
		status,
		headers: { 'content-type': 'application/json' }
	});
}

function urlOf(input: RequestInfo | URL): string {
	if (typeof input === 'string') return input;
	if (input instanceof URL) return input.href;
	return input.url;
}

describe('resumable 64 MiB uploadArtifact client', () => {
	afterEach(() => {
		setFetch((...args) => fetch(...args));
	});

	it('uploads multi-part files directly via R2 presigned_multipart and captures ETags', async () => {
		const payload = new Uint8Array(10);
		payload.set([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
		const file = new Blob([payload]) as Blob & { name?: string };
		file.name = 'win11.iso';
		const expectedSha = sha256Hex(payload);

		const apiCalls: { url: string; method: string; body?: unknown }[] = [];
		const r2Puts: { url: string; credentials?: RequestCredentials; bytes: number }[] = [];
		let part2Attempt = 0;

		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			const parsed: unknown = typeof init?.body === 'string' ? JSON.parse(init.body) : undefined;
			apiCalls.push({ url, method, body: parsed });

			if (url === '/api/images/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-r2-1',
						mode: 'presigned_multipart',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			if (url === '/api/images/uploads/up-r2-1/parts' && method === 'POST') {
				const nums = (parsed as { part_numbers: number[] }).part_numbers;
				return Promise.resolve(
					jsonRes({
						parts: nums.map((n) => ({
							part_number: n,
							url: `https://r2.example.com/part/${n}`,
							expires_at: '2026-12-12T00:15:00Z'
						}))
					})
				);
			}
			if (url === '/api/images/uploads/up-r2-1/complete' && method === 'POST') {
				return Promise.resolve(jsonRes({ id: 'img-1', sha256: expectedSha }));
			}
			return Promise.reject(new Error(`Unexpected API call: ${method} ${url}`));
		});

		const progressEvents: UploadProgress[] = [];
		const result = await uploadArtifact<{ id: string }>({
			endpoint: '/images/uploads',
			file,
			start: { purpose: 'iso', catalog_id: 'win11-24h2' },
			onProgress: (p) => progressEvents.push(p),
			retryDelayMs: 0,
			fetchImpl: (input, init) => {
				const url = urlOf(input);
				const bytes = init?.body instanceof Uint8Array ? init.body.byteLength : 0;
				r2Puts.push({ url, credentials: init?.credentials, bytes });
				// Simulate a transient 503 on part 2 first attempt to verify re-sign + retry.
				if (url.endsWith('/part/2') && part2Attempt++ === 0) {
					return Promise.resolve(new Response('transient', { status: 503 }));
				}
				const num = url.split('/').pop();
				return Promise.resolve(
					new Response(null, { status: 200, headers: { ETag: `"etag-${num}"` } })
				);
			}
		});

		expect(result.id).toBe('img-1');
		// Part sizes must be uniform (4, 4, 2) and sent with credentials: 'omit'.
		expect(r2Puts.map((p) => p.bytes)).toEqual([4, 4, 4, 2]);
		expect(r2Puts.every((p) => p.credentials === 'omit')).toBe(true);

		const completeCall = apiCalls.find((c) => c.url.endsWith('/complete'));
		expect(completeCall?.body).toEqual({
			sha256: expectedSha,
			parts: [
				{ part_number: 1, etag: '"etag-1"' },
				{ part_number: 2, etag: '"etag-2"' },
				{ part_number: 3, etag: '"etag-3"' }
			]
		});
		expect(progressEvents.some((p) => p.phase === 'completing')).toBe(true);
	});

	it('raises an actionable CORS error if R2 omits the ETag header', async () => {
		const file = new Blob([new Uint8Array([1, 2, 3])]);
		setFetch((input) => {
			const url = urlOf(input);
			if (url === '/api/images/uploads') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-etag',
						mode: 'presigned_multipart',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			return Promise.resolve(
				jsonRes({
					parts: [{ part_number: 1, url: 'https://r2.example.com/part/1', expires_at: '' }]
				})
			);
		});

		await expect(
			uploadArtifact({
				endpoint: '/images/uploads',
				file,
				start: { purpose: 'iso', catalog_id: 'win11-24h2' },
				retryDelayMs: 0,
				fetchImpl: () => Promise.resolve(new Response(null, { status: 200 }))
			})
		).rejects.toThrow(/ETag/);
	});

	it('uploads via LocalFS chunked PATCH with X-Chunk-Sha256 and HEAD resume on retry', async () => {
		const payload = new Uint8Array([11, 22, 33, 44, 55, 66, 77, 88]);
		const file = new Blob([payload]) as Blob & { name?: string };
		file.name = 'agent.msi';
		const expectedSha = sha256Hex(payload);

		const patches: { offset: string; sha: string | null; len: number }[] = [];
		let completeBody: unknown;
		let failedOnce = false;
		let serverWritten = 0;

		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			if (url === '/api/packs/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-fs-1',
						mode: 'chunked',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			if (url === '/api/packs/uploads/up-fs-1/complete' && method === 'POST') {
				completeBody = typeof init?.body === 'string' ? JSON.parse(init.body) : undefined;
				return Promise.resolve(jsonRes({ id: 'art-1', file_name: 'agent.msi', size_bytes: 8 }));
			}
			return Promise.reject(new Error(`Unexpected API call: ${method} ${url}`));
		});

		const res = await uploadArtifact<{ id: string }>({
			endpoint: '/packs/uploads',
			file,
			start: { purpose: 'pack_artifact', pack_id: 'p1', os: 'windows' },
			retryDelayMs: 0,
			fetchImpl: (input, init) => {
				const url = urlOf(input);
				const method = init?.method ?? 'GET';
				if (method === 'HEAD') {
					return Promise.resolve(
						new Response(null, {
							status: 200,
							headers: { 'x-upload-offset': String(serverWritten) }
						})
					);
				}
				if (method === 'PATCH') {
					const u = new URL(url, 'https://lab.example.com');
					const offset = u.searchParams.get('offset') ?? '0';
					const bytes = init?.body as Uint8Array;
					const headers = new Headers(init?.headers);
					const sha = headers.get('x-chunk-sha256');
					patches.push({ offset, sha, len: bytes.byteLength });
					if (offset === '4' && !failedOnce) {
						failedOnce = true;
						// Simulate server received first 2 bytes of chunk 2 before returning 502.
						serverWritten = 6;
						return Promise.resolve(new Response('bad gateway', { status: 502 }));
					}
					serverWritten = Number(offset) + bytes.byteLength;
					return Promise.resolve(new Response(null, { status: 204 }));
				}
				return Promise.reject(new Error(`Unexpected fetch: ${method} ${url}`));
			}
		});

		expect(res.id).toBe('art-1');
		expect(patches).toEqual([
			{ offset: '0', sha: sha256Hex(payload.subarray(0, 4)), len: 4 },
			{ offset: '4', sha: sha256Hex(payload.subarray(4, 8)), len: 4 },
			{ offset: '6', sha: sha256Hex(payload.subarray(6, 8)), len: 2 }
		]);
		expect(completeBody).toEqual({ sha256: expectedSha });
	});

	it('recovers from 409 offset conflict on LocalFS chunked PATCH via HEAD probe', async () => {
		const payload = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]);
		const file = new Blob([payload]) as Blob & { name?: string };
		file.name = 'tool.msi';
		const expectedSha = sha256Hex(payload);

		const patches: string[] = [];
		let conflicted = false;

		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			if (url === '/api/packs/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-409',
						mode: 'chunked',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			if (url === '/api/packs/uploads/up-409/complete' && method === 'POST') {
				return Promise.resolve(jsonRes({ id: 'art-409', sha256: expectedSha }));
			}
			return Promise.reject(new Error(`Unexpected API call: ${method} ${url}`));
		});

		const res = await uploadArtifact<{ id: string }>({
			endpoint: '/packs/uploads',
			file,
			start: { purpose: 'pack_artifact', pack_id: 'p1', os: 'windows' },
			retryDelayMs: 0,
			fetchImpl: (input, init) => {
				const url = urlOf(input);
				const method = init?.method ?? 'GET';
				if (method === 'HEAD') {
					return Promise.resolve(
						new Response(null, { status: 200, headers: { 'x-upload-offset': '4' } })
					);
				}
				if (method === 'PATCH') {
					const offset = new URL(url, 'https://lab.example.com').searchParams.get('offset') ?? '0';
					patches.push(offset);
					if (offset === '0' && !conflicted) {
						conflicted = true;
						return Promise.resolve(
							jsonRes({ code: 'conflict', message: 'offset mismatch', hint: null }, 409)
						);
					}
					return Promise.resolve(new Response(null, { status: 204 }));
				}
				return Promise.reject(new Error(`Unexpected fetch: ${method} ${url}`));
			}
		});

		expect(res.id).toBe('art-409');
		// First chunk got 409, HEAD reported offset 4 (chunk 1 already committed), then chunk 2 sent at offset 4.
		expect(patches).toEqual(['0', '4']);
	});

	it('rethrows AbortError during HEAD resume probe instead of continuing into PATCH', async () => {
		const payload = new Uint8Array([1, 2, 3, 4]);
		const file = new Blob([payload]);
		const controller = new AbortController();
		let patchCalls = 0;

		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			if (url === '/api/packs/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-abort',
						mode: 'chunked',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			return Promise.reject(new Error(`Unexpected API call: ${method} ${url}`));
		});

		await expect(
			uploadArtifact({
				endpoint: '/packs/uploads',
				file,
				start: { purpose: 'pack_artifact', pack_id: 'p1', os: 'windows' },
				signal: controller.signal,
				retryDelayMs: 0,
				fetchImpl: (_input, init) => {
					const method = init?.method ?? 'GET';
					if (method === 'PATCH') {
						patchCalls += 1;
						return Promise.resolve(new Response('transient', { status: 502 }));
					}
					if (method === 'HEAD') {
						controller.abort();
						return Promise.reject(new DOMException('Aborted', 'AbortError'));
					}
					return Promise.reject(new Error(`Unexpected fetch: ${method}`));
				}
			})
		).rejects.toMatchObject({ name: 'AbortError' });

		expect(patchCalls).toBe(1);
	});
});
