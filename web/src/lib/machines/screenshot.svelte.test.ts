import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import vm from 'node:vm';
import { compileModule } from 'svelte/compiler';
import ts from 'typescript';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
	createLiveScreenshot as CreateLiveScreenshotFn,
	LiveScreenshot,
	LiveScreenshotOptions
} from './screenshot.svelte.js';

interface SvelteSignal<T> {
	readonly __brand: T;
}

interface SvelteClientRuntime {
	state<T>(value: T): SvelteSignal<T>;
	get<T>(signal: SvelteSignal<T>): T;
	set<T>(signal: SvelteSignal<T>, value: T, proxy?: boolean): T;
	untrack<T>(fn: () => T): T;
	effect_root(fn: () => void): () => void;
	flush(): void;
}

const requireFromHere = createRequire(import.meta.url);
const clientRuntimeUrl = pathToFileURL(
	requireFromHere.resolve('svelte/internal/client')
).toString();
const svelteClient = (await import(/* @vite-ignore */ clientRuntimeUrl)) as SvelteClientRuntime;

interface FakeImageInstance {
	src: string;
	onload: (() => void) | null;
	onerror: (() => void) | null;
}

interface FakeObserverInstance {
	callback: (entries: { isIntersecting: boolean }[]) => void;
	observed: HTMLElement[];
	disconnected: boolean;
}

interface FetchCall {
	url: string;
	init: RequestInit;
	resolve: (res: Response) => void;
	reject: (err: unknown) => void;
}

class FakeEnv {
	visibilityState: DocumentVisibilityState = 'visible';
	visibilityListeners = new Set<() => void>();
	fetchCalls: FetchCall[] = [];
	images: FakeImageInstance[] = [];
	observers: FakeObserverInstance[] = [];
	createdUrls: string[] = [];
	revokedUrls: string[] = [];
	#urlSeq = 0;

	readonly document = {
		get visibilityState(): DocumentVisibilityState {
			return envRef.current.visibilityState;
		},
		addEventListener: (event: string, fn: () => void) => {
			if (event === 'visibilitychange') this.visibilityListeners.add(fn);
		},
		removeEventListener: (event: string, fn: () => void) => {
			if (event === 'visibilitychange') this.visibilityListeners.delete(fn);
		}
	};

	readonly URL = {
		createObjectURL: (_blob: Blob) => {
			const next = `blob:shot-${++this.#urlSeq}`;
			this.createdUrls.push(next);
			return next;
		},
		revokeObjectURL: (u: string) => {
			this.revokedUrls.push(u);
		}
	};

	readonly fetch = (input: string, init: RequestInit = {}): Promise<Response> => {
		return new Promise<Response>((resolve, reject) => {
			this.fetchCalls.push({ url: input, init, resolve, reject });
			init.signal?.addEventListener(
				'abort',
				() => reject(new DOMException('Aborted', 'AbortError')),
				{ once: true }
			);
		});
	};

	readonly Image = class implements FakeImageInstance {
		src = '';
		onload: (() => void) | null = null;
		onerror: (() => void) | null = null;
		constructor() {
			envRef.current.images.push(this);
		}
	};

	readonly IntersectionObserver = class {
		#record: FakeObserverInstance;
		constructor(cb: (entries: { isIntersecting: boolean }[]) => void) {
			this.#record = { callback: cb, observed: [], disconnected: false };
			envRef.current.observers.push(this.#record);
		}
		observe(el: HTMLElement) {
			this.#record.observed.push(el);
		}
		disconnect() {
			this.#record.disconnected = true;
		}
	};

	setVisibility(state: DocumentVisibilityState) {
		this.visibilityState = state;
		for (const fn of [...this.visibilityListeners]) fn();
	}
}

const envRef: { current: FakeEnv } = { current: new FakeEnv() };

/**
 * Compile `screenshot.svelte.ts` with Svelte's client compiler so `$effect` and its teardown
 * closures execute against Svelte's client reactivity graph under Vitest's Node environment.
 */
function loadClientCreateLiveScreenshot(): typeof CreateLiveScreenshotFn {
	const rawTs = readFileSync(new URL('./screenshot.svelte.ts', import.meta.url), 'utf8');
	const transpiled = ts.transpileModule(rawTs, {
		compilerOptions: {
			target: ts.ScriptTarget.ESNext,
			module: ts.ModuleKind.ESNext,
			verbatimModuleSyntax: false
		}
	}).outputText;

	const withoutImports = transpiled.replace(/^import[\s\S]*?;\s*$/gm, '');
	const compiled = compileModule(withoutImports, {
		generate: 'client',
		filename: 'screenshot.svelte.ts'
	}).js.code;

	const body = compiled
		.replace(/^import \* as \$ from ['"]svelte\/internal\/client['"];\s*$/m, '')
		.replace(/^export function /gm, 'function ');

	const sandbox = {
		$: svelteClient,
		untrack: <T>(fn: () => T) => svelteClient.untrack(fn),
		AbortController,
		encodeURIComponent,
		setInterval: (fn: () => void, ms?: number) => globalThis.setInterval(fn, ms),
		clearInterval: (id: ReturnType<typeof setInterval>) => globalThis.clearInterval(id),
		get fetch() {
			return envRef.current.fetch;
		},
		get URL() {
			return envRef.current.URL;
		},
		get Image() {
			return envRef.current.Image;
		},
		get document() {
			return envRef.current.document;
		},
		get IntersectionObserver() {
			return envRef.current.IntersectionObserver;
		},
		exports: {} as { createLiveScreenshot?: typeof CreateLiveScreenshotFn }
	};
	vm.runInNewContext(`${body}\nexports.createLiveScreenshot = createLiveScreenshot;`, sandbox, {
		filename: 'screenshot.svelte.ts'
	});
	if (!sandbox.exports.createLiveScreenshot) {
		throw new Error('Failed to load compiled createLiveScreenshot');
	}
	return sandbox.exports.createLiveScreenshot;
}

const createLiveScreenshot = loadClientCreateLiveScreenshot();

async function flushMicrotasks(): Promise<void> {
	for (let i = 0; i < 8; i++) await Promise.resolve();
}

function okBlobResponse(): Response {
	return {
		ok: true,
		blob: () => Promise.resolve(new Blob(['png-bytes'], { type: 'image/png' }))
	} as unknown as Response;
}

function makeHarness(initial: {
	machineId: string;
	enabled: boolean;
	intervalMs?: number;
	element?: HTMLElement;
}) {
	const idSig = svelteClient.state(initial.machineId);
	const enabledSig = svelteClient.state(initial.enabled);
	const elSig = svelteClient.state<HTMLElement | undefined>(initial.element);

	let shot!: LiveScreenshot;
	const destroy = svelteClient.effect_root(() => {
		const opts: LiveScreenshotOptions = {
			machineId: () => svelteClient.get(idSig),
			enabled: () => svelteClient.get(enabledSig),
			intervalMs: initial.intervalMs,
			...(initial.element !== undefined ? { element: () => svelteClient.get(elSig) } : {})
		};
		shot = createLiveScreenshot(opts);
	});
	svelteClient.flush();

	return {
		shot,
		setMachineId(next: string) {
			svelteClient.set(idSig, next, true);
			svelteClient.flush();
		},
		setEnabled(next: boolean) {
			svelteClient.set(enabledSig, next, true);
			svelteClient.flush();
		},
		destroy() {
			destroy();
			svelteClient.flush();
		}
	};
}

beforeEach(() => {
	vi.useFakeTimers();
	envRef.current = new FakeEnv();
});

afterEach(() => {
	vi.useRealTimers();
});

describe('createLiveScreenshot', () => {
	it('does not fetch when disabled or machineId is empty', () => {
		const h1 = makeHarness({ machineId: 'm-1', enabled: false });
		const h2 = makeHarness({ machineId: '', enabled: true });
		try {
			expect(envRef.current.fetchCalls).toHaveLength(0);
			expect(h1.shot.url).toBeNull();
			expect(h1.shot.refreshing).toBe(false);
			expect(h2.shot.url).toBeNull();
			// Manual refresh while inactive is a safe no-op.
			h1.shot.refresh();
			expect(envRef.current.fetchCalls).toHaveLength(0);
		} finally {
			h1.destroy();
			h2.destroy();
		}
	});

	it('double-buffers screenshots, revokes superseded object URLs, and cleans up on teardown', async () => {
		const h = makeHarness({ machineId: 'm 1/a', enabled: true, intervalMs: 10_000 });
		try {
			expect(envRef.current.fetchCalls).toHaveLength(1);
			expect(envRef.current.fetchCalls[0]?.url).toBe(
				'/api/machines/m%201%2Fa/screenshot?preview=true'
			);
			expect(envRef.current.fetchCalls[0]?.init.cache).toBe('no-store');
			expect(h.shot.refreshing).toBe(true);
			expect(h.shot.url).toBeNull();

			envRef.current.fetchCalls[0]!.resolve(okBlobResponse());
			await flushMicrotasks();
			expect(envRef.current.images).toHaveLength(1);
			expect(h.shot.url).toBeNull(); // still preloading off-screen

			envRef.current.images[0]!.onload?.();
			await flushMicrotasks();
			expect(h.shot.url).toBe('blob:shot-1');
			expect(h.shot.refreshing).toBe(false);
			expect(envRef.current.revokedUrls).toEqual([]);

			// Second capture replaces URL and revokes the previous object URL.
			h.shot.refresh();
			expect(envRef.current.fetchCalls).toHaveLength(2);
			envRef.current.fetchCalls[1]!.resolve(okBlobResponse());
			await flushMicrotasks();
			envRef.current.images[1]!.onload?.();
			await flushMicrotasks();

			expect(h.shot.url).toBe('blob:shot-2');
			expect(envRef.current.revokedUrls).toEqual(['blob:shot-1']);
		} finally {
			h.destroy();
		}

		// Teardown revokes the active URL, removes listeners, and disables refresh().
		expect(h.shot.url).toBeNull();
		expect(h.shot.refreshing).toBe(false);
		expect(envRef.current.revokedUrls).toEqual(['blob:shot-1', 'blob:shot-2']);
		expect(envRef.current.visibilityListeners.size).toBe(0);

		h.shot.refresh();
		expect(envRef.current.fetchCalls).toHaveLength(2);
	});

	it('revokes failed preload URLs without dropping the previous screenshot, and clears URL on HTTP error', async () => {
		const h = makeHarness({ machineId: 'm-2', enabled: true });
		try {
			// 1st capture succeeds.
			envRef.current.fetchCalls[0]!.resolve(okBlobResponse());
			await flushMicrotasks();
			envRef.current.images[0]!.onload?.();
			await flushMicrotasks();
			expect(h.shot.url).toBe('blob:shot-1');

			// 2nd capture returns corrupt image (onerror): candidate URL revoked, previous URL preserved.
			h.shot.refresh();
			envRef.current.fetchCalls[1]!.resolve(okBlobResponse());
			await flushMicrotasks();
			envRef.current.images[1]!.onerror?.();
			await flushMicrotasks();
			expect(h.shot.url).toBe('blob:shot-1');
			expect(envRef.current.revokedUrls).toEqual(['blob:shot-2']);

			// 3rd capture fails with HTTP 409: clears and revokes the active screenshot URL.
			h.shot.refresh();
			envRef.current.fetchCalls[2]!.resolve({ ok: false, status: 409 } as unknown as Response);
			await flushMicrotasks();
			expect(h.shot.url).toBeNull();
			expect(envRef.current.revokedUrls).toEqual(['blob:shot-2', 'blob:shot-1']);
		} finally {
			h.destroy();
		}
	});

	it('aborts in-flight capture when refresh() is triggered concurrently and cleans up on machine switch', async () => {
		const h = makeHarness({ machineId: 'm-a', enabled: true });
		try {
			const firstCall = envRef.current.fetchCalls[0]!;
			expect(firstCall.init.signal?.aborted).toBe(false);

			// Triggering a second refresh aborts the first request cleanly.
			h.shot.refresh();
			expect(firstCall.init.signal?.aborted).toBe(true);
			await flushMicrotasks();

			const secondCall = envRef.current.fetchCalls[1]!;
			secondCall.resolve(okBlobResponse());
			await flushMicrotasks();
			envRef.current.images[0]!.onload?.();
			await flushMicrotasks();
			expect(h.shot.url).toBe('blob:shot-1');

			// Switching machineId tears down old effect (revoking old URL) and starts fresh fetch.
			h.setMachineId('m-b');
			expect(h.shot.url).toBeNull();
			expect(envRef.current.revokedUrls).toEqual(['blob:shot-1']);
			expect(envRef.current.fetchCalls).toHaveLength(3);
			expect(envRef.current.fetchCalls[2]?.url).toBe('/api/machines/m-b/screenshot?preview=true');

			// Disabling aborts in-flight fetch for m-b.
			h.setEnabled(false);
			expect(envRef.current.fetchCalls[2]?.init.signal?.aborted).toBe(true);
			expect(h.shot.refreshing).toBe(false);
		} finally {
			h.destroy();
		}
	});

	it('pauses interval polling while document is hidden or scrolled off-screen and resumes on visibility', async () => {
		const fakeEl = {} as HTMLElement;
		const h = makeHarness({
			machineId: 'm-vis',
			enabled: true,
			intervalMs: 5_000,
			element: fakeEl
		});
		try {
			// With IntersectionObserver present, waits until element intersects.
			expect(envRef.current.observers).toHaveLength(1);
			expect(envRef.current.observers[0]?.observed).toEqual([fakeEl]);
			expect(envRef.current.fetchCalls).toHaveLength(0);

			// Off-screen ticks do not poll.
			await vi.advanceTimersByTimeAsync(15_000);
			expect(envRef.current.fetchCalls).toHaveLength(0);

			// Becoming visible triggers an immediate capture.
			envRef.current.observers[0]!.callback([{ isIntersecting: true }]);
			expect(envRef.current.fetchCalls).toHaveLength(1);
			envRef.current.fetchCalls[0]!.resolve(okBlobResponse());
			await flushMicrotasks();
			envRef.current.images[0]!.onload?.();
			await flushMicrotasks();

			// Interval polls while visible & intersecting.
			await vi.advanceTimersByTimeAsync(5_000);
			expect(envRef.current.fetchCalls).toHaveLength(2);

			// Tab hidden pauses interval polling.
			envRef.current.setVisibility('hidden');
			await vi.advanceTimersByTimeAsync(15_000);
			expect(envRef.current.fetchCalls).toHaveLength(2);

			// Returning to visible triggers an immediate refresh.
			envRef.current.setVisibility('visible');
			expect(envRef.current.fetchCalls).toHaveLength(3);
		} finally {
			h.destroy();
		}

		expect(envRef.current.observers[0]?.disconnected).toBe(true);
	});
});
