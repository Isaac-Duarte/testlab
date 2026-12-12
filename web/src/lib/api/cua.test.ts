import { afterEach, describe, expect, it, vi } from 'vitest';
import {
	getMachineHitl,
	getMachineTrajectory,
	getRecordingTrajectory,
	resumeHitl,
	startHeadlessRecording,
	stopHeadlessRecording,
	takeoverHitl
} from './cua.js';

const jsonRes = (body: unknown, status = 200) =>
	new Response(JSON.stringify(body), {
		status,
		headers: { 'content-type': 'application/json' }
	});

afterEach(() => {
	vi.unstubAllGlobals();
});

describe('cua API client helpers', () => {
	it('calls HITL machine state, takeover, and resume endpoints with exact paths and payloads', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation(() =>
			Promise.resolve(
				jsonRes({
					paused: true,
					active_approval_id: 'ap-1',
					verifier_locked: false,
					approvals: []
				})
			)
		);
		vi.stubGlobal('fetch', fetchMock);

		const state = await getMachineHitl('m-1');
		expect(state.paused).toBe(true);
		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/machines/m-1/hitl', {
			method: 'GET',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});

		await takeoverHitl('m-1', 'ap-1');
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/machines/m-1/hitl/ap-1/takeover', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});

		await resumeHitl('m-1', 'ap-1', { approved: true, note: 'Verified MFA code' });
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/machines/m-1/hitl/ap-1/resume', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ approved: true, note: 'Verified MFA code' })
		});
	});

	it('calls recording trajectory, machine trajectory, and headless recording endpoints', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation(() => Promise.resolve(jsonRes([])));
		vi.stubGlobal('fetch', fetchMock);

		await getRecordingTrajectory('rec-1');
		expect(fetchMock).toHaveBeenNthCalledWith(1, '/api/recordings/rec-1/trajectory', {
			method: 'GET',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});

		await getRecordingTrajectory('rec-1', 250);
		expect(fetchMock).toHaveBeenNthCalledWith(2, '/api/recordings/rec-1/trajectory?limit=250', {
			method: 'GET',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});

		await getMachineTrajectory('m-1', 100);
		expect(fetchMock).toHaveBeenNthCalledWith(3, '/api/machines/m-1/trajectory?limit=100', {
			method: 'GET',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});

		await startHeadlessRecording('m-1', { protocol: 'vnc' });
		expect(fetchMock).toHaveBeenNthCalledWith(4, '/api/machines/m-1/recordings/headless/start', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ protocol: 'vnc' })
		});

		await stopHeadlessRecording('m-1');
		expect(fetchMock).toHaveBeenNthCalledWith(5, '/api/machines/m-1/recordings/headless/stop', {
			method: 'POST',
			signal: undefined,
			redirect: 'manual',
			headers: undefined,
			body: undefined
		});
	});
});
