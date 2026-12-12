import { afterEach, describe, expect, it } from 'vitest';
import { api, errorFromResponse, LabApiError, queryString, request, setFetch } from './client.js';
import { joinSentences, sentence, toUiError } from './errors.js';

const json = (status: number, body: unknown) =>
	new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

afterEach(() => setFetch((...a) => fetch(...a)));

describe('sentence', () => {
	it('drops log-style prefixes, capitalises and ends with a full stop', () => {
		expect(sentence('not enough capacity: only 3 GB free')).toBe('Only 3 GB free.');
		expect(sentence('backend error: libvirt timed out')).toBe('Libvirt timed out.');
		expect(sentence('Already fine!')).toBe('Already fine!');
		expect(sentence('  ')).toBe('');
	});
	it('keeps a leading machine name, path or address as it is', () => {
		expect(sentence("max-stopped isn't running")).toBe("max-stopped isn't running.");
		expect(sentence('/srv/iso/x.iso: not found')).toBe('/srv/iso/x.iso: not found.');
		expect(sentence('win11 is busy')).toBe('win11 is busy.');
		expect(sentence('the machine is busy')).toBe('The machine is busy.');
		expect(sentence('msiexec shows its help dialog')).toBe('msiexec shows its help dialog.');
		expect(sentence('labctl doctor says why')).toBe('labctl doctor says why.');
	});
	it('doesn’t add a stop after one inside quotes or brackets', () => {
		expect(sentence('It said “done.”')).toBe('It said “done.”');
		expect(sentence('Run it (as root.)')).toBe('Run it (as root.)');
	});
});

describe('joinSentences', () => {
	it('ends each part with exactly one stop', () => {
		expect(
			joinSentences(
				'Couldn’t save “Lab”',
				'"x" is neither an option nor a NAME=value property.',
				'msiexec shows its help dialog'
			)
		).toBe(
			'Couldn’t save “Lab”. "x" is neither an option nor a NAME=value property. msiexec shows its help dialog.'
		);
		expect(joinSentences('Done!', '', null, undefined, 'Next?')).toBe('Done! Next?');
		expect(joinSentences()).toBe('');
	});
});

describe('errorFromResponse', () => {
	it('keeps the server’s message and hint', async () => {
		const e = await errorFromResponse(
			json(409, { code: 'conflict', message: 'machine is busy', hint: 'wait for the job' })
		);
		expect(e).toBeInstanceOf(LabApiError);
		expect(e.status).toBe(409);
		expect(e.body).toEqual({
			code: 'conflict',
			message: 'machine is busy',
			hint: 'wait for the job'
		});
	});
	it('keeps the field a validation error is about', async () => {
		const e = await errorFromResponse(
			json(400, { code: 'invalid', message: 'bad tenant', hint: null, field: 'tenant' })
		);
		expect(e.body.field).toBe('tenant');
		expect(toUiError(e, 'Couldn’t save').field).toBe('tenant');
	});
	it('treats a proxy page on 502–504 as “couldn’t reach”', async () => {
		const e = await errorFromResponse(new Response('<html>Bad gateway</html>', { status: 502 }));
		expect(e.body.code).toBe('network');
	});
	it('says “unexpected error” for other non-JSON answers', async () => {
		const e = await errorFromResponse(new Response('oops', { status: 500 }));
		expect(e.body.code).toBe('http');
		expect(e.body.message).toContain('HTTP 500');
	});
});

describe('toUiError', () => {
	it('with context: title is what happened, detail is the server’s reason', () => {
		const u = toUiError(
			new LabApiError(409, {
				code: 'capacity',
				message: 'not enough capacity: needs 8 GB, 3 GB free',
				hint: null
			}),
			'Couldn’t start win11'
		);
		expect(u).toMatchObject({
			title: 'Couldn’t start win11',
			detail: 'Needs 8 GB, 3 GB free.',
			code: 'capacity',
			retryable: false
		});
		expect(u.hint).toContain('Stop a machine');
	});
	it('without context: the message is the title', () => {
		const u = toUiError(
			new LabApiError(404, { code: 'not_found', message: 'Machine not found.', hint: null })
		);
		expect(u).toMatchObject({ title: 'Machine not found', detail: '', retryable: false });
	});
	it('server errors and “no answer” can be retried', () => {
		expect(
			toUiError(new LabApiError(500, { code: 'internal', message: 'x', hint: null })).retryable
		).toBe(true);
		expect(
			toUiError(new LabApiError(0, { code: 'network', message: 'x', hint: null })).retryable
		).toBe(true);
		expect(
			toUiError(new LabApiError(403, { code: 'forbidden', message: 'x', hint: 'ask Dana' })).hint
		).toBe('Ask Dana.');
		expect(
			toUiError(new LabApiError(401, { code: 'unauthenticated', message: 'x', hint: null })).hint
		).toBe('Sign in again to continue.');
		expect(
			toUiError(
				new LabApiError(429, {
					code: 'rate_limited',
					message: 'Too many requests',
					hint: null
				})
			)
		).toMatchObject({
			code: 'rate_limited',
			retryable: true,
			hint: 'Wait a moment, then try again.'
		});
		expect(
			toUiError(
				new LabApiError(429, {
					code: 'rate_limited',
					message: 'Too many requests',
					hint: 'Try again in 3 seconds.'
				})
			)
		).toMatchObject({
			code: 'rate_limited',
			retryable: true,
			hint: 'Try again in 3 seconds.'
		});
	});
	it('keeps the field a validation error is about', () => {
		const u = toUiError(
			new LabApiError(400, {
				code: 'invalid',
				message: 'bad command',
				hint: null,
				field: 'windows.command'
			}),
			'Couldn’t save'
		);
		expect(u.field).toBe('windows.command');
		expect(
			toUiError(new LabApiError(400, { code: 'invalid', message: 'x', hint: null })).field
		).toBeUndefined();
	});
	it('maps a failed job’s error (ApiError-shaped)', () => {
		const u = toUiError(
			{ code: 'backend', message: 'backend error: disk full', hint: null },
			'Couldn’t create x'
		);
		expect(u).toMatchObject({ status: -1, detail: 'Disk full.', retryable: true });
	});
	it('maps anything else to a page error', () => {
		expect(toUiError(new TypeError('x is undefined'))).toMatchObject({
			code: 'client',
			retryable: true
		});
	});
});

describe('request', () => {
	it('turns a network failure into status 0 with a plain message', async () => {
		setFetch(() => Promise.reject(new TypeError('Failed to fetch')));
		const err = (await request('GET', '/me').catch((e: unknown) => e)) as LabApiError;
		expect(err).toBeInstanceOf(LabApiError);
		expect(err.status).toBe(0);
		expect(err.body.message).toBe('Couldn’t reach Testlab');
	});
	it('sends JSON and reads JSON; 204 is undefined', async () => {
		const seen: RequestInit[] = [];
		setFetch((_u, init) => {
			seen.push(init ?? {});
			return Promise.resolve(
				init?.method === 'DELETE' ? new Response(null, { status: 204 }) : json(202, { id: 'j1' })
			);
		});
		expect(await api.startMachine('m1')).toEqual({ id: 'j1' });
		expect(await request('DELETE', '/x')).toBeUndefined();
		expect(seen[0]?.method).toBe('POST');
	});
	it('builds query strings, skipping empty values', () => {
		expect(queryString({ all: true, limit: 5, machine_id: undefined })).toBe('?all=true&limit=5');
		expect(queryString(undefined)).toBe('');
	});
});
