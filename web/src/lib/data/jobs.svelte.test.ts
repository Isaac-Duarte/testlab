import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Job } from '#lib/api/types/Job.js';
import { jobs, MAX_TERMINAL_JOBS } from './jobs.svelte.js';
import { toasts } from './toasts.svelte.js';

function makeJob(overrides: Partial<Job> = {}): Job {
	return {
		id: 'j1',
		kind: 'start_machine',
		state: 'running',
		machine_id: 'm1',
		user_id: 'u1',
		message: 'Starting machine',
		progress: 0.2,
		eta_seconds: 10,
		step_index: null,
		step_count: null,
		step_label: null,
		steps: [],
		error: null,
		created_at: '2026-12-09T10:00:00Z',
		updated_at: '2026-12-09T10:00:01Z',
		...overrides
	};
}

function resetStores() {
	for (const t of [...toasts.list]) toasts.dismiss(t.id);
	for (const id of Object.keys(jobs.byId)) delete jobs.byId[id];
	for (const id of Object.keys(jobs.log)) delete jobs.log[id];
	jobs.loaded = false;
}

beforeEach(() => {
	vi.useFakeTimers();
	resetStores();
});

afterEach(() => {
	resetStores();
	// Let any active backup poller observe empty tracked/waiter sets and clear itself before restoring real timers.
	vi.advanceTimersByTime(5000);
	vi.unstubAllGlobals();
	vi.useRealTimers();
});

describe('jobs store', () => {
	it('tracks active jobs oldest-first, picks newest active per machine, and deduplicates log lines', () => {
		jobs.upsert(
			makeJob({
				id: 'j-later',
				machine_id: 'm1',
				created_at: '2026-12-09T10:02:00Z',
				updated_at: '2026-12-09T10:02:01Z',
				message: 'Second'
			})
		);
		jobs.upsert(
			makeJob({
				id: 'j-first',
				machine_id: 'm1',
				state: 'queued',
				created_at: '2026-12-09T10:01:00Z',
				updated_at: '2026-12-09T10:01:01Z',
				message: 'Queued'
			})
		);
		jobs.upsert(
			makeJob({
				id: 'j-done',
				machine_id: 'm1',
				state: 'succeeded',
				created_at: '2026-12-09T10:05:00Z',
				updated_at: '2026-12-09T10:05:01Z',
				message: 'Done'
			})
		);

		expect(jobs.active.map((j) => j.id)).toEqual(['j-first', 'j-later']);
		expect(jobs.activeFor('m1')?.id).toBe('j-later');
		expect(jobs.activeFor('m-other')).toBeUndefined();

		// Duplicate consecutive messages are ignored; newer messages append.
		jobs.upsert(
			makeJob({
				id: 'j-later',
				updated_at: '2026-12-09T10:02:02Z',
				message: 'Second'
			})
		);
		jobs.upsert(
			makeJob({
				id: 'j-later',
				updated_at: '2026-12-09T10:02:03Z',
				message: 'Third'
			})
		);
		// Stale update is ignored.
		jobs.upsert(
			makeJob({
				id: 'j-later',
				updated_at: '2026-12-09T10:02:00Z',
				message: 'Stale'
			})
		);
		expect(jobs.log['j-later']?.map((l) => l.message)).toEqual(['Second', 'Third']);
	});

	it('manages tracked job toasts and callbacks for succeeded, failed, and cancelled outcomes', () => {
		const onDone = vi.fn<(j: Job) => void>();
		const running = makeJob({ id: 'j-ok', state: 'running' });
		jobs.track(running, {
			running: 'Starting vm-1',
			done: 'vm-1 is running',
			doneBody: 'Ready to connect',
			failed: 'Couldn’t start vm-1',
			onDone
		});

		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({ kind: 'job', title: 'Starting vm-1', jobId: 'j-ok' });

		const succeeded = makeJob({
			id: 'j-ok',
			state: 'succeeded',
			updated_at: '2026-12-09T10:00:05Z',
			message: 'Running'
		});
		jobs.upsert(succeeded);

		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({
			kind: 'success',
			title: 'vm-1 is running',
			body: 'Ready to connect'
		});
		expect(onDone).toHaveBeenCalledWith(succeeded);

		// Failed job: error toast includes custom failActions and retry.
		for (const t of [...toasts.list]) toasts.dismiss(t.id);
		const retry = vi.fn<() => void>();
		const forceStop = vi.fn<() => void>();
		const onFailDone = vi.fn<(j: Job) => void>();
		jobs.track(makeJob({ id: 'j-fail', state: 'running' }), {
			running: 'Stopping vm-1',
			failed: 'Couldn’t stop vm-1',
			retry,
			failActions: () => [{ label: 'Force stop', run: forceStop }],
			onDone: onFailDone
		});
		const failed = makeJob({
			id: 'j-fail',
			state: 'failed',
			updated_at: '2026-12-09T10:00:06Z',
			error: { code: 'backend', message: 'backend error: guest timed out', hint: 'Try force stop' }
		});
		jobs.upsert(failed);

		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({
			kind: 'error',
			title: 'Couldn’t stop vm-1',
			body: 'Guest timed out.',
			hint: 'Try force stop.'
		});
		expect(toasts.list[0]?.actions?.map((a) => a.label)).toEqual(['Force stop', 'Try again']);
		toasts.list[0]?.actions?.[0]?.run();
		toasts.list[0]?.actions?.[1]?.run();
		expect(forceStop).toHaveBeenCalledOnce();
		expect(retry).toHaveBeenCalledOnce();
		expect(onFailDone).toHaveBeenCalledWith(failed);

		// Cancelled job: info toast rewrites "Couldn’t " -> "Cancelled: ".
		for (const t of [...toasts.list]) toasts.dismiss(t.id);
		jobs.track(makeJob({ id: 'j-cancel', state: 'running' }), {
			running: 'Building image',
			failed: 'Couldn’t build image'
		});
		jobs.upsert(
			makeJob({
				id: 'j-cancel',
				state: 'cancelled',
				updated_at: '2026-12-09T10:00:07Z',
				message: 'Cancelled'
			})
		);
		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({
			kind: 'info',
			title: 'Cancelled: build image',
			body: 'Nothing else changed.'
		});
	});

	it('finishes immediately when a fast job already completed over SSE before track() runs', () => {
		const onDone = vi.fn<(j: Job) => void>();
		const finished = makeJob({
			id: 'j-fast',
			state: 'succeeded',
			updated_at: '2026-12-09T10:00:05Z'
		});
		jobs.upsert(finished);

		jobs.track(makeJob({ id: 'j-fast', state: 'queued', updated_at: '2026-12-09T10:00:01Z' }), {
			running: 'Starting fast',
			done: 'fast is running',
			failed: 'Couldn’t start fast',
			onDone
		});

		expect(onDone).toHaveBeenCalledWith(finished);
		expect(toasts.list).toHaveLength(1);
		expect(toasts.list[0]).toMatchObject({ kind: 'success', title: 'fast is running' });
	});

	it('resolves waitFor immediately for terminal jobs and upon completion for active jobs', async () => {
		const done = makeJob({ id: 'j-already', state: 'succeeded' });
		jobs.upsert(done);
		await expect(jobs.waitFor('j-already')).resolves.toEqual(done);

		jobs.upsert(makeJob({ id: 'j-wait', state: 'running' }));
		const pending = jobs.waitFor('j-wait');
		const terminal = makeJob({
			id: 'j-wait',
			state: 'succeeded',
			updated_at: '2026-12-09T10:00:10Z'
		});
		jobs.upsert(terminal);
		await expect(pending).resolves.toEqual(terminal);
	});

	it('loads initial jobs via API and marks loaded even when the request fails', async () => {
		const j = makeJob({ id: 'j-loaded' });
		vi.stubGlobal(
			'fetch',
			vi.fn<typeof fetch>().mockResolvedValue(
				new Response(JSON.stringify([j]), {
					status: 200,
					headers: { 'content-type': 'application/json' }
				})
			)
		);
		await jobs.load();
		expect(jobs.loaded).toBe(true);
		expect(jobs.byId['j-loaded']).toEqual(j);

		resetStores();
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockRejectedValue(new TypeError('offline')));
		await jobs.load();
		expect(jobs.loaded).toBe(true);
		expect(Object.keys(jobs.byId)).toHaveLength(0);
	});

	it('polls tracked jobs when SSE goes quiet and stops once they finish', async () => {
		const finished = makeJob({
			id: 'j-poll',
			state: 'succeeded',
			updated_at: '2026-12-09T10:00:20Z'
		});
		const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(
			new Response(JSON.stringify(finished), {
				status: 200,
				headers: { 'content-type': 'application/json' }
			})
		);
		vi.stubGlobal('fetch', fetchMock);

		const onDone = vi.fn<(j: Job) => void>();
		jobs.track(makeJob({ id: 'j-poll', state: 'running' }), {
			failed: 'Couldn’t finish poll',
			onDone
		});

		await vi.advanceTimersByTimeAsync(5000);
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/jobs/j-poll',
			expect.objectContaining({ method: 'GET' })
		);
		expect(onDone).toHaveBeenCalledWith(finished);

		// Next tick clears the interval because no tracked jobs or waiters remain.
		fetchMock.mockClear();
		await vi.advanceTimersByTimeAsync(10_000);
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it('caps terminal job history while keeping active jobs and newest terminal jobs', () => {
		jobs.upsert(
			makeJob({
				id: 'active-old',
				state: 'running',
				created_at: '2026-12-01T00:00:00Z',
				updated_at: '2026-12-01T00:00:01Z'
			})
		);
		jobs.upsert(
			makeJob({
				id: 'active-queued',
				state: 'queued',
				created_at: '2026-12-01T00:00:02Z',
				updated_at: '2026-12-01T00:00:03Z'
			})
		);

		const totalTerminal = MAX_TERMINAL_JOBS + 5;
		for (let i = 0; i < totalTerminal; i += 1) {
			const ts = new Date(Date.UTC(2026, 11, 9, 10, 0, i)).toISOString();
			jobs.upsert(
				makeJob({
					id: `term-${String(i).padStart(3, '0')}`,
					state: 'succeeded',
					created_at: ts,
					updated_at: ts,
					message: `Done ${i}`
				})
			);
		}

		expect(jobs.byId['active-old']).toBeDefined();
		expect(jobs.byId['active-queued']).toBeDefined();
		expect(Object.keys(jobs.byId)).toHaveLength(MAX_TERMINAL_JOBS + 2);
		for (let i = 0; i < 5; i += 1) {
			const id = `term-${String(i).padStart(3, '0')}`;
			expect(jobs.byId[id]).toBeUndefined();
			expect(jobs.log[id]).toBeUndefined();
		}
		for (let i = 5; i < totalTerminal; i += 1) {
			const id = `term-${String(i).padStart(3, '0')}`;
			expect(jobs.byId[id]).toBeDefined();
			expect(jobs.log[id]).toHaveLength(1);
		}
	});
});
