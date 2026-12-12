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

	it('uses direct PUT through client fetchImpl for small pack and profile artifacts', async () => {
		const seen: { url: string; method: string; contentType: string | null }[] = [];
		setFetch((input, init) => {
			const headers = new Headers(init?.headers);
			seen.push({
				url: urlOf(input),
				method: init?.method ?? 'GET',
				contentType: headers.get('content-type')
			});
			return Promise.resolve(
				jsonRes({
					file_name: 'installer.msi',
					size_bytes: 5,
					sha256: 'abc',
					source: 'upload'
				})
			);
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
		expect(seen[0]).toEqual({
			url: '/api/packs/p1/artifacts/windows?file_name=installer.msi',
			method: 'PUT',
			contentType: 'application/octet-stream'
		});
		expect(progress.map((p) => p.phase)).toEqual(['uploading', 'completing']);

		await uploadPackOrProfileArtifact({
			packId: 'p1',
			profileId: 'prof-1',
			os: 'linux',
			file
		});
		expect(seen[1]).toEqual({
			url: '/api/pack-profiles/prof-1/artifacts/linux?file_name=installer.msi',
			method: 'PUT',
			contentType: 'application/octet-stream'
		});
	});

	it('switches to resumable /packs/uploads when forceResumable is set', async () => {
		const calls: string[] = [];
		setFetch((input, init) => {
			const url = urlOf(input);
			const method = init?.method ?? 'GET';
			calls.push(`${method} ${url}`);
			if (url === '/api/packs/uploads' && method === 'POST') {
				return Promise.resolve(
					jsonRes({
						upload_id: 'up-pack-1',
						mode: 'chunked',
						part_size_bytes: 4,
						expires_at: '2026-12-12T00:00:00Z'
					})
				);
			}
			if (method === 'PATCH') {
				return Promise.resolve(new Response(null, { status: 204 }));
			}
			if (url === '/api/packs/uploads/up-pack-1/complete' && method === 'POST') {
				return Promise.resolve(
					jsonRes({ file_name: 'big.pkg', size_bytes: 4, sha256: 'def', source: 'upload' })
				);
			}
			return Promise.reject(new Error(`Unexpected call: ${method} ${url}`));
		});

		const file = new File([new Uint8Array([9, 8, 7, 6])], 'big.pkg');
		const res = await uploadPackOrProfileArtifact({
			packId: 'p1',
			os: 'mac_os',
			file,
			forceResumable: true
		});
		expect(res.file_name).toBe('big.pkg');
		expect(calls).toEqual([
			'POST /api/packs/uploads',
			'PATCH /api/packs/uploads/up-pack-1?offset=0',
			'POST /api/packs/uploads/up-pack-1/complete'
		]);
	});
});
