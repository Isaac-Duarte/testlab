import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MAX_TOASTS, toasts } from './toasts.svelte.js';

function clearToasts() {
	for (const t of [...toasts.list]) toasts.dismiss(t.id);
}

beforeEach(() => {
	vi.useFakeTimers();
	clearToasts();
});

afterEach(() => {
	clearToasts();
	vi.useRealTimers();
});

describe('toasts store', () => {
	it('returns newest toasts first and caps visible toasts at MAX_TOASTS', () => {
		const id1 = toasts.error('First', 'd1', undefined);
		const id2 = toasts.error('Second', 'd2', undefined);
		const id3 = toasts.error('Third', 'd3', undefined);
		const id4 = toasts.error('Fourth', 'd4', undefined);

		expect(toasts.list).toHaveLength(4);
		expect(toasts.visible).toHaveLength(MAX_TOASTS);
		expect(toasts.visible.map((t) => t.id)).toEqual([id4, id3, id2]);

		// Dismissing a visible toast reveals the older queued toast underneath.
		toasts.dismiss(id4);
		expect(toasts.visible.map((t) => t.id)).toEqual([id3, id2, id1]);
	});

	it('auto-dismisses success and info toasts after 6 s, while job and error toasts persist', () => {
		const successId = toasts.success('Saved', 'Details');
		const infoId = toasts.push({ kind: 'info', title: 'Heads up' });
		const jobId = toasts.push({ kind: 'job', title: 'Starting vm', jobId: 'j1' });
		const errorId = toasts.error('Failed', 'Disk full', 'Free up space');

		vi.advanceTimersByTime(5999);
		expect(toasts.list.map((t) => t.id)).toEqual([successId, infoId, jobId, errorId]);

		vi.advanceTimersByTime(1);
		expect(toasts.list.map((t) => t.id)).toEqual([jobId, errorId]);

		vi.advanceTimersByTime(60_000);
		expect(toasts.list.map((t) => t.id)).toEqual([jobId, errorId]);
	});

	it('updates job-linked toasts and arms auto-dismiss when transitioning to success', () => {
		const id = toasts.push({ kind: 'job', title: 'Starting vm', jobId: 'j1' });
		vi.advanceTimersByTime(20_000);
		expect(toasts.list).toHaveLength(1);

		toasts.update(id, { kind: 'success', title: 'vm is running', body: 'Ready' });
		expect(toasts.list[0]).toMatchObject({
			id,
			kind: 'success',
			title: 'vm is running',
			body: 'Ready',
			jobId: 'j1'
		});

		vi.advanceTimersByTime(6000);
		expect(toasts.list).toHaveLength(0);
	});

	it('cancels the auto-dismiss timer when dismissed manually and ignores unknown ids', () => {
		const id = toasts.success('Quick notice');
		toasts.dismiss(id);
		toasts.dismiss(999_999);
		expect(toasts.list).toHaveLength(0);
		vi.advanceTimersByTime(10_000);
		expect(toasts.list).toHaveLength(0);
	});
});
