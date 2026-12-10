import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { tour } from './tour.svelte.js';

function createMemoryStorage(): Storage {
	const data = new Map<string, string>();
	return {
		get length() {
			return data.size;
		},
		clear() {
			data.clear();
		},
		getItem(key: string) {
			return data.get(key) ?? null;
		},
		key(index: number) {
			return [...data.keys()][index] ?? null;
		},
		removeItem(key: string) {
			data.delete(key);
		},
		setItem(key: string, value: string) {
			data.set(key, value);
		}
	};
}

const jsonRes = (body: unknown, status = 200) =>
	new Response(JSON.stringify(body), {
		status,
		headers: { 'content-type': 'application/json' }
	});

beforeEach(() => {
	tour.open = false;
	tour.step = 0;
	vi.stubGlobal('sessionStorage', createMemoryStorage());
});

afterEach(() => {
	tour.open = false;
	tour.step = 0;
	vi.unstubAllGlobals();
});

describe('tour store', () => {
	it('opens at step 0 and resets step progression when restarted', () => {
		tour.start();
		expect(tour.open).toBe(true);
		expect(tour.step).toBe(0);

		tour.step = 3;
		expect(tour.step).toBe(3);

		tour.start();
		expect(tour.open).toBe(true);
		expect(tour.step).toBe(0);
	});

	it('opens automatically on first visit when the server reports unseen', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonRes({ seen: false }));
		vi.stubGlobal('fetch', fetchMock);

		await tour.startIfNew();
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/me/tour',
			expect.objectContaining({ method: 'GET' })
		);
		expect(tour.open).toBe(true);
		expect(tour.step).toBe(0);
	});

	it('stays closed when the server reports seen or when the tour API fails', async () => {
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockResolvedValue(jsonRes({ seen: true })));
		await tour.startIfNew();
		expect(tour.open).toBe(false);

		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockRejectedValue(new TypeError('offline')));
		await expect(tour.startIfNew()).resolves.toBeUndefined();
		expect(tour.open).toBe(false);
	});

	it('remembers completion in sessionStorage, sends PUT /api/me/tour, and swallows PUT failures', async () => {
		const fetchMock = vi.fn<typeof fetch>().mockResolvedValue(jsonRes({ seen: true }));
		vi.stubGlobal('fetch', fetchMock);

		tour.start();
		tour.step = 4;
		tour.finish();

		expect(tour.open).toBe(false);
		expect(sessionStorage.getItem('testlab-tour-done')).toBe('1');
		expect(fetchMock).toHaveBeenCalledWith('/api/me/tour', {
			method: 'PUT',
			signal: undefined,
			redirect: 'manual',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ seen: true })
		});

		// Subsequent startIfNew skips the network check because sessionStorage is set.
		fetchMock.mockClear();
		await tour.startIfNew();
		expect(fetchMock).not.toHaveBeenCalled();
		expect(tour.open).toBe(false);

		// A failing PUT still closes the tour without throwing.
		sessionStorage.clear();
		vi.stubGlobal('fetch', vi.fn<typeof fetch>().mockRejectedValue(new TypeError('500')));
		tour.start();
		expect(() => tour.finish()).not.toThrow();
		expect(tour.open).toBe(false);
	});
});
