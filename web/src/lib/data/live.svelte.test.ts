import type { QueryClient } from '@tanstack/svelte-query';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { setFetch } from '#lib/api/client.js';
import { live } from './live.svelte.js';

class FakeEventSource {
	static instances: FakeEventSource[] = [];
	url: string;
	onopen: (() => void) | null = null;
	onmessage: ((ev: { data: string }) => void) | null = null;
	onerror: (() => void) | null = null;
	closed = false;

	constructor(url: string) {
		this.url = url;
		FakeEventSource.instances.push(this);
	}

	close() {
		this.closed = true;
	}
}

const flushMicrotasks = async () => {
	for (let i = 0; i < 6; i++) await Promise.resolve();
};

const fakeQc = {
	invalidateQueries: vi.fn().mockResolvedValue(undefined)
} as unknown as QueryClient;

beforeEach(() => {
	vi.useFakeTimers();
	FakeEventSource.instances = [];
	vi.stubGlobal('EventSource', FakeEventSource);
	vi.stubGlobal('window', {
		addEventListener: vi.fn(),
		removeEventListener: vi.fn()
	});
	vi.stubGlobal('document', {
		visibilityState: 'visible',
		addEventListener: vi.fn(),
		removeEventListener: vi.fn()
	});
});

afterEach(() => {
	live.stop();
	// Reset expired state between tests by starting & stopping cleanly if needed.
	setFetch((...args) => fetch(...args));
	vi.useRealTimers();
	vi.unstubAllGlobals();
});

describe('live SSE session expiry detection', () => {
	it('probes /api/me after 2 consecutive errors and stops reconnecting on 302/opaqueredirect', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation((url) => {
			const href = typeof url === 'string' ? url : url instanceof URL ? url.href : url.url;
			if (href.startsWith('/api/jobs')) {
				return Promise.resolve(
					new Response('[]', { status: 200, headers: { 'content-type': 'application/json' } })
				);
			}
			// Simulate a 302 redirect (opaqueredirect under redirect:'manual') from an expired session.
			return Promise.resolve({
				type: 'opaqueredirect',
				status: 0,
				ok: false
			} as unknown as Response);
		});
		setFetch(fetchMock);

		live.start(fakeQc);
		expect(FakeEventSource.instances).toHaveLength(1);
		const first = FakeEventSource.instances[0]!;
		first.onopen?.();
		expect(live.status).toBe('live');

		// 1st error: schedules reconnect, does NOT probe /api/me yet.
		first.onerror?.();
		expect(live.status).toBe('reconnecting');
		expect(fetchMock).not.toHaveBeenCalledWith('/api/me', expect.anything());

		// Advance timers so 2nd EventSource connects.
		await vi.advanceTimersByTimeAsync(2000);
		expect(FakeEventSource.instances).toHaveLength(2);
		const second = FakeEventSource.instances[1]!;

		// 2nd consecutive error: probes /api/me -> opaqueredirect -> status becomes 'expired'.
		second.onerror?.();
		await flushMicrotasks();

		expect(fetchMock).toHaveBeenCalledWith(
			'/api/me',
			expect.objectContaining({ method: 'GET', redirect: 'manual' })
		);
		expect(live.status).toBe('expired');

		// No further reconnect attempts even after long delay.
		await vi.advanceTimersByTimeAsync(60_000);
		expect(FakeEventSource.instances).toHaveLength(2);
	});

	it('keeps reconnecting when /api/me probe fails with a transient network error', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockImplementation((url) => {
			const href = typeof url === 'string' ? url : url instanceof URL ? url.href : url.url;
			if (href.startsWith('/api/jobs')) {
				return Promise.resolve(
					new Response('[]', { status: 200, headers: { 'content-type': 'application/json' } })
				);
			}
			return Promise.resolve(new Response('Bad Gateway', { status: 502 }));
		});
		setFetch(fetchMock);

		live.start(fakeQc);
		const es1 = FakeEventSource.instances[0]!;
		es1.onopen?.();
		es1.onerror?.();
		await vi.advanceTimersByTimeAsync(2000);
		const es2 = FakeEventSource.instances[1]!;
		es2.onerror?.();
		await flushMicrotasks();

		expect(live.status).toBe('reconnecting');
		await vi.advanceTimersByTimeAsync(5000);
		expect(FakeEventSource.instances).toHaveLength(3);
	});
});
