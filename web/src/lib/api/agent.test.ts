import { afterEach, describe, expect, it, vi } from 'vitest';
import { agentApi } from './agent.js';
import type { CreateAgentProfileRequest } from './types/CreateAgentProfileRequest.js';
import type { UpdateAgentProfileRequest } from './types/UpdateAgentProfileRequest.js';

const okJson = (body: unknown = {}) =>
	new Response(JSON.stringify(body), {
		status: 200,
		headers: { 'content-type': 'application/json' }
	});

afterEach(() => {
	vi.unstubAllGlobals();
});

describe('agentApi', () => {
	it('requests profile list, single profile, and machine agent with AbortSignal forwarding', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation(() => Promise.resolve(okJson()));
		vi.stubGlobal('fetch', fetchMock);
		const signal = new AbortController().signal;

		await agentApi.profiles(signal);
		await agentApi.profile('prof/1', signal);
		await agentApi.machineAgent('vm/alpha', signal);

		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/agent-profiles', {
			method: 'GET',
			signal,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/agent-profiles/prof%2F1', {
			method: 'GET',
			signal,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/machines/vm%2Falpha/agent', {
			method: 'GET',
			signal,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
	});

	it('sends typed bodies for profile create, update, delete, revealCode, and downloadInstaller', async () => {
		const fetchMock = vi
			.fn<typeof fetch>()
			.mockImplementation((_url, init) =>
				Promise.resolve(
					init?.method === 'DELETE' ? new Response(null, { status: 204 }) : okJson({ id: 'p1' })
				)
			);
		vi.stubGlobal('fetch', fetchMock);

		const createBody: CreateAgentProfileRequest = {
			name: 'Lab tenant',
			tenant: 'lab.example.com',
			code: 'REG-1234',
			group: 'qa'
		};
		const updateBody: UpdateAgentProfileRequest = {
			tenant: 'lab2.example.com',
			proxy: ''
		};

		await agentApi.createProfile(createBody);
		await agentApi.updateProfile('p/1', updateBody);
		await agentApi.deleteProfile('p/1');
		await agentApi.revealCode('p/1');
		await agentApi.downloadInstaller('p/1', 'windows');

		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/agent-profiles', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(createBody)
		});
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/agent-profiles/p%2F1', {
			method: 'PATCH',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify(updateBody)
		});
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/agent-profiles/p%2F1', {
			method: 'DELETE',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(4, '/api/agent-profiles/p%2F1/reveal-code', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(
			5,
			'/api/agent-profiles/p%2F1/installers/windows/download',
			{
				method: 'POST',
				signal: undefined,
				redirect: 'manual',
				headers: undefined,
				body: undefined
			}
		);
	});

	it('sends machine agent action paths and typed payloads', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation(() => Promise.resolve(okJson()));
		vi.stubGlobal('fetch', fetchMock);

		await agentApi.install('m/1', 'p1');
		await agentApi.install('m/1', 'p1', true);
		await agentApi.uninstall('m/1');
		await agentApi.check('m/1');
		await agentApi.collectLogs('m/1');
		await agentApi.guidedStep('m/1', 'p1', 2, true);
		await agentApi.guidedComplete('m/1', 'p1');

		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/machines/m%2F1/agent/install', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ profile_id: 'p1', start_on_first_boot: false })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/machines/m%2F1/agent/install', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ profile_id: 'p1', start_on_first_boot: true })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/machines/m%2F1/agent/uninstall', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(4, '/api/machines/m%2F1/agent/check', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(5, '/api/machines/m%2F1/agent/logs', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
		expect(fetchMock).toHaveBeenNthCalledWith(6, '/api/machines/m%2F1/agent/guided-step', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ profile_id: 'p1', index: 2, done: true })
		});
		expect(fetchMock).toHaveBeenNthCalledWith(7, '/api/machines/m%2F1/agent/guided-complete', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ profile_id: 'p1' })
		});
	});
});
