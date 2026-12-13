import { afterEach, describe, expect, it } from 'vitest';
import { setFetch } from './client.js';
import { uploadPackOrProfileArtifact } from './packs.js';
import type { UploadProgress } from './uploads.js';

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

describe('uploadPackOrProfileArtifact', () => {
	afterEach(() => {
		setFetch((...args) => fetch(...args));
	});

	it('uploads both pack and profile artifacts via resumable /packs/uploads', async () => {
		const calls: { url: string; method: string; body?: unknown }[] = [];
		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as unknown) : undefined;
			calls.push({ url, method, body });
			if (url === '/api/packs/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-pack-1',
						mode: 'chunked',
						part_size_bytes: 16,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			if (method === 'PATCH') {
				return Promise.resolve(new Response(null, { status: 204 }));
			}
			if (url === '/api/packs/uploads/up-pack-1/complete' && method === 'POST') {
				return Promise.resolve(
					jsonRes({ file_name: 'installer.msi', size_bytes: 5, sha256: 'abc', source: 'upload' })
				);
			}
			return Promise.reject(new Error(`Unexpected call: ${method} ${url}`));
		});

		const progress: UploadProgress[] = [];
		const file = new File([new Uint8Array([1, 2, 3, 4, 5])], 'installer.msi');
		const packArt = await uploadPackOrProfileArtifact({
			packId: 'p1',
			os: 'windows',
			file,
			onProgress: (p) => progress.push(p)
		});
		expect(packArt.file_name).toBe('installer.msi');
		expect(calls.map((c) => `${c.method} ${c.url}`)).toEqual([
			'POST /api/packs/uploads',
			'PATCH /api/packs/uploads/up-pack-1?offset=0',
			'POST /api/packs/uploads/up-pack-1/complete'
		]);
		expect(calls[0]?.body).toMatchObject({
			purpose: 'pack_artifact',
			pack_id: 'p1',
			os: 'windows',
			file_name: 'installer.msi'
		});
		expect(progress.map((p) => p.phase)).toContain('completing');

		calls.length = 0;
		await uploadPackOrProfileArtifact({
			packId: 'p1',
			profileId: 'prof-1',
			os: 'linux',
			file
		});
		expect(calls[0]?.body).toMatchObject({
			purpose: 'pack_artifact',
			pack_id: 'p1',
			profile_id: 'prof-1',
			os: 'linux',
			file_name: 'installer.msi'
		});
	});
});
