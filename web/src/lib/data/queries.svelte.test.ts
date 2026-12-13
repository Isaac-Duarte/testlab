import {
	environmentManager,
	QueriesObserver,
	QueryObserver,
	type QueryObserverResult
} from '@tanstack/svelte-query';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { packsApi } from '#lib/api/packs.js';
import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
import { emptyPackManifest } from '#lib/domain/packs.js';
import { packDetailsQueryOptions, packQueryOptions } from './queries.svelte.js';
import { createQueryClient, keys } from './query.js';

function makePack(id: string, name: string): SoftwarePack {
	const manifest = emptyPackManifest();
	manifest.slug = id;
	manifest.name = name;
	return {
		id,
		slug: id,
		name,
		version: '1.0.0',
		description: `${name} pack`,
		category: 'general',
		source: 'ui',
		manifest,
		artifacts: [],
		profile_count: 0,
		machine_count: 0,
		scope: 'global',
		visibility: 'everyone',
		allowed_roles: [],
		allowed_group_ids: [],
		shared_user_ids: [],
		can_edit: true,
		required_node_labels: [],
		created_at: '2026-12-09T10:00:00Z',
		updated_at: '2026-12-09T10:00:00Z'
	};
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (reason?: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

async function flushMicrotasks(): Promise<void> {
	for (let i = 0; i < 6; i++) await Promise.resolve();
}

function readCombined(observer: QueriesObserver, opts: ReturnType<typeof packDetailsQueryOptions>) {
	const [raw] = observer.getOptimisticResult(opts.queries, undefined);
	return opts.combine(raw as QueryObserverResult<SoftwarePack, Error>[]);
}

beforeEach(() => {
	// Vitest runs in Node where TanStack Query defaults to server mode (no observer fetches).
	environmentManager.setIsServer(() => false);
});

afterEach(() => {
	environmentManager.setIsServer(() => true);
	vi.restoreAllMocks();
});

describe('packDetailsQueryOptions & packQueryOptions', () => {
	it('shares the TanStack Query cache between packDetailsQuery and packQuery', async () => {
		const client = createQueryClient();
		const packA = makePack('pack-a', 'Pack A');
		const getPack = vi.spyOn(packsApi, 'getPack').mockResolvedValue(packA);

		const initial = packDetailsQueryOptions(['pack-a']);
		const observer = new QueriesObserver(client, initial.queries);
		const unsubDetails = observer.subscribe(() => {});
		let unsubSingle: (() => void) | undefined;

		try {
			expect(getPack).toHaveBeenCalledTimes(1);
			expect(getPack).toHaveBeenCalledWith('pack-a', expect.any(AbortSignal));

			await flushMicrotasks();
			expect(readCombined(observer, initial).byId['pack-a']).toEqual(packA);
			expect(client.getQueryData(keys.pack('pack-a'))).toEqual(packA);

			// Opening the install dialog for the same pack hits the shared cache without refetching.
			const singleObserver = new QueryObserver(client, packQueryOptions('pack-a'));
			unsubSingle = singleObserver.subscribe(() => {});
			await flushMicrotasks();

			expect(singleObserver.getCurrentResult().data).toEqual(packA);
			expect(getPack).toHaveBeenCalledTimes(1);
		} finally {
			unsubSingle?.();
			unsubDetails();
			client.clear();
		}
	});

	it('deduplicates duplicate pack IDs and concurrent in-flight requests', async () => {
		const client = createQueryClient();
		const packA = makePack('pack-a', 'Pack A');
		const reqA = deferred<SoftwarePack>();
		const getPack = vi.spyOn(packsApi, 'getPack').mockImplementation(() => reqA.promise);

		const opts = packDetailsQueryOptions(['pack-a', 'pack-a', '']);
		expect(opts.queries).toHaveLength(1);

		const detailsObserver = new QueriesObserver(client, opts.queries);
		const singleObserver = new QueryObserver(client, packQueryOptions('pack-a'));
		const unsubDetails = detailsObserver.subscribe(() => {});
		const unsubSingle = singleObserver.subscribe(() => {});

		try {
			// Both packDetailsQuery (with duplicate IDs) and packQuery share one in-flight request.
			expect(getPack).toHaveBeenCalledTimes(1);
			expect(readCombined(detailsObserver, opts).isPending).toBe(true);

			reqA.resolve(packA);
			await flushMicrotasks();

			expect(readCombined(detailsObserver, opts).byId).toEqual({ 'pack-a': packA });
			expect(singleObserver.getCurrentResult().data).toEqual(packA);
			expect(getPack).toHaveBeenCalledTimes(1);
		} finally {
			unsubSingle();
			unsubDetails();
			client.clear();
		}
	});

	it('aborts/ignores stale in-flight manifests on machine switch and serves cached manifests when returning', async () => {
		const client = createQueryClient();
		const packA = makePack('pack-a', 'Machine A Pack');
		const packB = makePack('pack-b', 'Machine B Pack');
		const reqA = deferred<SoftwarePack>();
		const reqB = deferred<SoftwarePack>();
		let signalA: AbortSignal | undefined;

		const getPack = vi.spyOn(packsApi, 'getPack').mockImplementation((id, signal) => {
			if (id === 'pack-a') {
				signalA = signal;
				return reqA.promise;
			}
			if (id === 'pack-b') return reqB.promise;
			return Promise.reject(new Error(`unexpected pack ${id}`));
		});

		let current = packDetailsQueryOptions(['pack-a']);
		const observer = new QueriesObserver(client, current.queries);
		const read = () => readCombined(observer, current);
		const switchTo = (ids: string[]) => {
			current = packDetailsQueryOptions(ids);
			observer.setQueries(current.queries);
		};
		const unsub = observer.subscribe(() => {});

		try {
			expect(getPack).toHaveBeenCalledTimes(1);
			expect(getPack).toHaveBeenNthCalledWith(1, 'pack-a', expect.any(AbortSignal));

			// Switch to Machine B while Machine A's pack manifest is still in flight.
			switchTo(['pack-b']);
			expect(signalA?.aborted).toBe(true);
			expect(getPack).toHaveBeenCalledTimes(2);
			expect(getPack).toHaveBeenNthCalledWith(2, 'pack-b', expect.any(AbortSignal));

			// Machine A's slow request resolves AFTER switching to Machine B.
			reqA.resolve(packA);
			await flushMicrotasks();

			// Machine B's view must NOT contain Machine A's pack manifest.
			expect(read().byId['pack-a']).toBeUndefined();
			expect(read().byId).toEqual({});

			// Machine B's request resolves and populates the shared cache.
			reqB.resolve(packB);
			await flushMicrotasks();
			expect(read().byId).toEqual({ 'pack-b': packB });

			// Switching to a machine with no installed packs clears byId without issuing fetches.
			switchTo([]);
			await flushMicrotasks();
			expect(read().byId).toEqual({});
			expect(getPack).toHaveBeenCalledTimes(2);

			// Switching back to Machine B serves pack-b from TanStack Query cache with no extra request.
			switchTo(['pack-b']);
			await flushMicrotasks();
			expect(read().byId).toEqual({ 'pack-b': packB });
			expect(getPack).toHaveBeenCalledTimes(2);
		} finally {
			unsub();
			client.clear();
		}
	});
});
