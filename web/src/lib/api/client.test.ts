import { afterEach, describe, expect, it, vi } from 'vitest';
import {
	api,
	isUnauthenticated,
	LabApiError,
	NETWORK_ERROR,
	queryString,
	request,
	requestText,
	SESSION_EXPIRED_ERROR
} from './client.js';

const jsonRes = (status: number, body: unknown) =>
	new Response(JSON.stringify(body), {
		status,
		headers: { 'content-type': 'application/json' }
	});

afterEach(() => {
	vi.unstubAllGlobals();
});

describe('queryString', () => {
	it('returns empty string for undefined or empty objects', () => {
		expect(queryString(undefined)).toBe('');
		expect(queryString({})).toBe('');
		expect(queryString({ a: undefined, b: undefined })).toBe('');
	});

	it('serializes strings, numbers, and booleans while skipping undefined', () => {
		expect(queryString({ all: true, limit: 25, machine_id: 'm-1', after: undefined })).toBe(
			'?all=true&limit=25&machine_id=m-1'
		);
	});

	it('URL-encodes special characters in keys and values', () => {
		expect(queryString({ q: 'a b&c=d/e', action: 'machine.create' })).toBe(
			'?q=a+b%26c%3Dd%2Fe&action=machine.create'
		);
	});
});

describe('request and HTTP verbs', () => {
	it('handles GET, POST, PUT, PATCH, DELETE and 204 No Content', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation((_url, init) => {
			if (init?.method === 'DELETE') return Promise.resolve(new Response(null, { status: 204 }));
			return Promise.resolve(jsonRes(200, { ok: true, method: init?.method }));
		});
		vi.stubGlobal('fetch', fetchMock);

		expect(await request<{ ok: boolean }>('GET', '/health')).toEqual({ ok: true, method: 'GET' });
		expect(
			await request<{ ok: boolean }, { name: string }>('POST', '/machines', { name: 'vm1' })
		).toEqual({
			ok: true,
			method: 'POST'
		});
		expect(
			await request<{ ok: boolean }, { value: string }>('PUT', '/settings/help', { value: 'hi' })
		).toEqual({
			ok: true,
			method: 'PUT'
		});
		expect(
			await request<{ ok: boolean }, { shared: boolean }>('PATCH', '/machines/m1', { shared: true })
		).toEqual({
			ok: true,
			method: 'PATCH'
		});
		expect(await request<void>('DELETE', '/images/img1')).toBeUndefined();

		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/health', {
			method: 'GET',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/machines', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ name: 'vm1' })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/settings/help', {
			method: 'PUT',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ value: 'hi' })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(4, '/api/machines/m1', {
			method: 'PATCH',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ shared: true })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(5, '/api/images/img1', {
			method: 'DELETE',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
	});

	it('URL-encodes dynamic path segments in api helpers', async () => {
		const fetchMock = vi
			.fn<typeof fetch>()
			.mockImplementation(() => Promise.resolve(jsonRes(200, {})));
		vi.stubGlobal('fetch', fetchMock);

		await api.machine('id/with spaces?x=1');
		await api.revertSnapshot('m/1', 'snap#2/clean');
		await api.setting('help/contact');
		await api.resizeMachine('m/1', { vcpus: 8, memory_mib: 16384, restart: true });
		await api.machineJobs('m/1', { limit: 25, offset: 50 });
		await api.machineAudit('m/1', { limit: 50, offset: 0 });

		expect(fetchMock).toHaveBeenNthCalledWith(
			1,
			'/api/machines/id%2Fwith%20spaces%3Fx%3D1',
			expect.objectContaining({ method: 'GET' })
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			2,
			'/api/machines/m%2F1/snapshots/snap%232%2Fclean/revert',
			expect.objectContaining({ method: 'POST' })
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			3,
			'/api/settings/help%2Fcontact',
			expect.objectContaining({ method: 'GET' })
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			4,
			'/api/machines/m%2F1/resize',
			expect.objectContaining({
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ vcpus: 8, memory_mib: 16384, restart: true })
			})
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			5,
			'/api/machines/m%2F1/jobs?limit=25&offset=50',
			expect.objectContaining({ method: 'GET' })
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			6,
			'/api/machines/m%2F1/audit?limit=50&offset=0',
			expect.objectContaining({ method: 'GET' })
		);
	});

	it('forwards AbortSignal and rethrows AbortError without wrapping', async () => {
		const controller = new AbortController();
		const abortErr = new DOMException('Aborted', 'AbortError');
		const fetchMock = vi.fn<typeof fetch>().mockRejectedValue(abortErr);
		vi.stubGlobal('fetch', fetchMock);

		await expect(api.machines({ all: true }, controller.signal)).rejects.toBe(abortErr);
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/machines?all=true',
			expect.objectContaining({ method: 'GET', signal: controller.signal })
		);
	});

	it('maps JSON API errors to LabApiError with status, code, hint, and field', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(
			jsonRes(400, {
				code: 'invalid',
				message: 'Name already in use',
				hint: 'Pick another name',
				field: 'name'
			})
		);
		vi.stubGlobal('fetch', fetchMock);

		let caught: unknown;
		try {
			await request('POST', '/machines', { name: 'dup' });
		} catch (e) {
			caught = e;
		}
		expect(caught).toBeInstanceOf(LabApiError);
		const apiErr = caught as LabApiError;
		expect(apiErr.status).toBe(400);
		expect(apiErr.message).toBe('Name already in use');
		expect(apiErr.body).toEqual({
			code: 'invalid',
			message: 'Name already in use',
			hint: 'Pick another name',
			field: 'name'
		});
	});

	it('maps network errors to status 0 LabApiError with NETWORK_ERROR', async () => {
		vi.stubGlobal(
			'fetch',
			vi.fn<typeof fetch>().mockRejectedValue(new TypeError('Failed to fetch'))
		);

		let caught: unknown;
		try {
			await api.me();
		} catch (e) {
			caught = e;
		}
		expect(caught).toBeInstanceOf(LabApiError);
		const apiErr = caught as LabApiError;
		expect(apiErr.status).toBe(0);
		expect(apiErr.body).toEqual(NETWORK_ERROR);
	});

	it('treats opaqueredirect, HTTP 302, and non-JSON 401 as session expired', async () => {
		const opaque = { type: 'opaqueredirect', status: 0, ok: false } as unknown as Response;
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockResolvedValue(opaque));
		await expect(api.me()).rejects.toMatchObject({
			status: 401,
			body: SESSION_EXPIRED_ERROR
		});

		const redirect302 = { type: 'default', status: 302, ok: false } as unknown as Response;
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockResolvedValue(redirect302));
		const err302 = await api.me().catch((e: unknown) => e);
		expect(isUnauthenticated(err302)).toBe(true);
		expect(err302).toMatchObject({ status: 401, body: SESSION_EXPIRED_ERROR });

		vi.stubGlobal(
			'fetch',
			vi.fn<typeof fetch>().mockResolvedValue(new Response('Unauthorized', { status: 401 }))
		);
		const err401 = await api.me().catch((e: unknown) => e);
		expect(isUnauthenticated(err401)).toBe(true);
		expect(err401).toMatchObject({ status: 401, body: SESSION_EXPIRED_ERROR });
	});

	it('calls API token endpoints', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation((_url, init) => {
			if (init?.method === 'DELETE') return Promise.resolve(new Response(null, { status: 204 }));
			if (init?.method === 'POST') return Promise.resolve(jsonRes(201, { secret: 'lab_1234_xyz' }));
			return Promise.resolve(jsonRes(200, []));
		});
		vi.stubGlobal('fetch', fetchMock);

		expect(await api.tokens()).toEqual([]);
		expect(
			await api.createToken({
				name: 'claude',
				scopes: ['lab:read', 'lab:vm'],
				machine_prefix: 'ai-',
				expires_in_days: 90
			})
		).toEqual({ secret: 'lab_1234_xyz' });
		expect(await api.revokeToken('tok/1')).toBeUndefined();

		expect(fetchMock).toHaveBeenNthCalledWith(
			1,
			'/api/tokens',
			expect.objectContaining({ method: 'GET', redirect: 'manual' })
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			2,
			'/api/tokens',
			expect.objectContaining({
				method: 'POST',
				redirect: 'manual',
				body: JSON.stringify({
					name: 'claude',
					scopes: ['lab:read', 'lab:vm'],
					machine_prefix: 'ai-',
					expires_in_days: 90
				})
			})
		);
		expect(fetchMock).toHaveBeenNthCalledWith(
			3,
			'/api/tokens/tok%2F1',
			expect.objectContaining({ method: 'DELETE', redirect: 'manual' })
		);
	});
});

describe('requestText', () => {
	it('returns plain text and forwards AbortSignal', async () => {
		const controller = new AbortController();
		const fetchMock = vi
			.fn<typeof fetch>()
			.mockResolvedValue(new Response('step 1\nstep 2\n', { status: 200 }));
		vi.stubGlobal('fetch', fetchMock);

		expect(await api.buildLog('job/1', controller.signal)).toBe('step 1\nstep 2\n');
		expect(fetchMock).toHaveBeenCalledWith('/api/images/logs/job%2F1', {
			signal: controller.signal,
			redirect: 'manual'
		});
	});

	it('maps non-2xx responses and network failures, while preserving AbortError', async () => {
		vi.stubGlobal(
			'fetch',
			vi
				.fn<typeof fetch>()
				.mockResolvedValue(
					jsonRes(404, { code: 'not_found', message: 'Log not found', hint: null })
				)
		);
		await expect(requestText('/images/logs/missing')).rejects.toMatchObject({
			status: 404,
			body: { code: 'not_found', message: 'Log not found', hint: null }
		});

		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockRejectedValue(new TypeError('offline')));
		await expect(requestText('/images/logs/x')).rejects.toMatchObject({
			status: 0,
			body: NETWORK_ERROR
		});

		const abortErr = new DOMException('Cancelled', 'AbortError');
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockRejectedValue(abortErr));
		await expect(requestText('/images/logs/x')).rejects.toBe(abortErr);
	});
});
