import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import vm from 'node:vm';
import { compileModule } from 'svelte/compiler';
import ts from 'typescript';
import { describe, expect, it, vi } from 'vitest';
import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { ConsolePhase, ConsoleSessionOptions } from '#lib/console/session.svelte.js';
import {
	interactiveConsoleUrl,
	type ConsoleControllerDeps,
	type ConsoleSessionLike,
	type createConsoleController as CreateConsoleControllerFn
} from './console-controller.svelte.js';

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

type MachineSummary = Pick<Machine, 'id' | 'name' | 'state'>;

interface FakeSessionRecord {
	machineId: string;
	machineName: string;
	requested: ConsoleProtocol | undefined;
	opts: ConsoleSessionOptions;
	session: FakeConsoleSession;
}

const requireFromHere = createRequire(import.meta.url);
const clientRuntimeUrl = pathToFileURL(
	requireFromHere.resolve('svelte/internal/client')
).toString();
const svelteClient = (await import(/* @vite-ignore */ clientRuntimeUrl)) as SvelteClientRuntime;

class FakeConsoleSession implements ConsoleSessionLike {
	readonly #phase = svelteClient.state<ConsolePhase>('requesting');
	readonly #readOnly: SvelteSignal<boolean>;
	mountedOn: HTMLElement | null = null;
	disposed = 0;
	setReadOnlyCalls: boolean[] = [];

	constructor(readOnly: boolean) {
		this.#readOnly = svelteClient.state(readOnly);
	}

	get phase(): ConsolePhase {
		return svelteClient.get(this.#phase);
	}

	set phase(next: ConsolePhase) {
		svelteClient.set(this.#phase, next, true);
	}

	get readOnly(): boolean {
		return svelteClient.get(this.#readOnly);
	}

	mount(host: HTMLElement): () => void {
		this.mountedOn = host;
		return () => {
			this.disposed += 1;
		};
	}

	setReadOnly(readOnly: boolean): void {
		this.setReadOnlyCalls.push(readOnly);
		svelteClient.set(this.#readOnly, readOnly, true);
		svelteClient.set(this.#phase, 'connecting', true);
	}
}

/**
 * Compile `console-controller.svelte.ts` with Svelte's client compiler so `$effect` and
 * `$derived` execute against Svelte's client reactivity graph even under Vitest's Node
 * environment (where Vite compiles `.svelte.ts` with `generate: 'server'` and elides `$effect`).
 */
function loadClientConsoleController(): {
	createConsoleController: typeof CreateConsoleControllerFn;
} {
	const rawTs = readFileSync(new URL('./console-controller.svelte.ts', import.meta.url), 'utf8');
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
		filename: 'console-controller.svelte.ts'
	}).js.code;

	const body = compiled
		.replace(/^import \* as \$ from ['"]svelte\/internal\/client['"];\s*$/m, '')
		.replace(/^export function /gm, 'function ');

	const sandbox = {
		$: svelteClient,
		untrack: <T>(fn: () => T) => svelteClient.untrack(fn),
		URLSearchParams,
		encodeURIComponent,
		ConsoleSession: class UnexpectedRealSession {},
		exports: {} as { createConsoleController?: typeof CreateConsoleControllerFn }
	};
	vm.runInNewContext(
		`${body}\nexports.createConsoleController = createConsoleController;`,
		sandbox,
		{ filename: 'console-controller.svelte.ts' }
	);
	if (!sandbox.exports.createConsoleController) {
		throw new Error('Failed to load compiled createConsoleController');
	}
	return { createConsoleController: sandbox.exports.createConsoleController };
}

const { createConsoleController } = loadClientConsoleController();

function makeHarness(initial: { url: string; machine: MachineSummary }) {
	const focus = vi.fn();
	const hostEl = { focus } as unknown as HTMLElement;
	const hostSig = svelteClient.state<HTMLElement | undefined>(hostEl);
	const machineSig = svelteClient.state<MachineSummary | undefined>(initial.machine);
	const urlSig = svelteClient.state<URL>(new URL(initial.url, 'http://localhost'));
	const sessions: FakeSessionRecord[] = [];

	const navigate = vi.fn((nextUrl: string) => {
		svelteClient.set(urlSig, new URL(nextUrl, 'http://localhost'), true);
		svelteClient.flush();
	});

	let controller!: ReturnType<typeof createConsoleController<FakeConsoleSession>>;
	const destroy = svelteClient.effect_root(() => {
		const deps: ConsoleControllerDeps<FakeConsoleSession> = {
			getHost: () => svelteClient.get(hostSig),
			getMachine: () => svelteClient.get(machineSig),
			getUrl: () => svelteClient.get(urlSig),
			navigate,
			createSession: (machineId, machineName, requested, _idleTimeoutMs, opts) => {
				const session = new FakeConsoleSession(!!opts.readOnly);
				sessions.push({ machineId, machineName, requested, opts, session });
				return session;
			}
		};
		controller = createConsoleController(deps);
	});
	svelteClient.flush();

	return {
		controller,
		sessions,
		focus,
		hostEl,
		navigate,
		setUrl(nextUrl: string) {
			svelteClient.set(urlSig, new URL(nextUrl, 'http://localhost'), true);
			svelteClient.flush();
		},
		setMachine(nextMachine: MachineSummary | undefined) {
			svelteClient.set(machineSig, nextMachine, true);
			svelteClient.flush();
		},
		flush() {
			svelteClient.flush();
		},
		destroy() {
			destroy();
			svelteClient.flush();
		}
	};
}

describe('interactiveConsoleUrl', () => {
	it('strips watch and read_only params while preserving protocol and record', () => {
		expect(interactiveConsoleUrl('m-1', new URLSearchParams('watch=1'))).toBe(
			'/machines/m-1/console'
		);
		expect(interactiveConsoleUrl('m-1', new URLSearchParams('read_only=true'))).toBe(
			'/machines/m-1/console'
		);
		expect(
			interactiveConsoleUrl('m 1', new URLSearchParams('watch=1&read_only=1&record=1&protocol=vnc'))
		).toBe('/machines/m%201/console?record=1&protocol=vnc');
	});
});

describe('createConsoleController', () => {
	it('tears down read-only ConsoleSession and mounts interactive session on Take over screen', async () => {
		const h = makeHarness({
			url: '/machines/m-cua-1/console?watch=1',
			machine: { id: 'm-cua-1', name: 'win11-cua', state: 'running' }
		});
		try {
			expect(h.sessions).toHaveLength(1);
			const first = h.sessions[0]!;
			expect(first.opts.readOnly).toBe(true);
			expect(first.opts.record).toBe(false);
			expect(first.session.mountedOn).toBe(h.hostEl);
			expect(h.controller.session).toBe(first.session);
			expect(h.controller.session?.readOnly).toBe(true);

			first.session.phase = 'connected';
			h.flush();

			await h.controller.takeover();

			expect(h.navigate).toHaveBeenCalledTimes(1);
			expect(h.navigate).toHaveBeenCalledWith('/machines/m-cua-1/console');
			expect(first.session.disposed).toBe(1);

			expect(h.sessions).toHaveLength(2);
			const second = h.sessions[1]!;
			expect(second.opts.readOnly).toBe(false);
			expect(second.opts.record).toBe(false);
			expect(second.session.mountedOn).toBe(h.hostEl);
			expect(h.controller.session).toBe(second.session);
			expect(h.controller.session?.readOnly).toBe(false);

			// Screen is focused once the new interactive session finishes connecting.
			expect(h.focus).not.toHaveBeenCalled();
			second.session.phase = 'connected';
			h.flush();
			expect(h.focus).toHaveBeenCalledTimes(1);
		} finally {
			h.destroy();
		}
	});

	it('does not remount on unrelated machine state polls or unrelated query params', () => {
		const h = makeHarness({
			url: '/machines/m-1/console?watch=1',
			machine: { id: 'm-1', name: 'ubuntu-1', state: 'starting' }
		});
		try {
			expect(h.sessions).toHaveLength(1);

			// Simulate periodic TanStack Query refetches returning new objects and state transitions.
			h.setMachine({ id: 'm-1', name: 'ubuntu-1', state: 'running' });
			h.setMachine({ id: 'm-1', name: 'ubuntu-1-renamed', state: 'running' });
			// Unrelated query parameter change should not re-trigger the console session effect.
			h.setUrl('/machines/m-1/console?watch=1&tab=logs');

			expect(h.sessions).toHaveLength(1);
			expect(h.sessions[0]!.session.disposed).toBe(0);
		} finally {
			h.destroy();
		}
	});

	it('remounts when protocol, read_only, or record URL params change and preserves record on takeover', async () => {
		const h = makeHarness({
			url: '/machines/m-2/console?watch=1&record=1',
			machine: { id: 'm-2', name: 'win11-rec', state: 'running' }
		});
		try {
			expect(h.sessions).toHaveLength(1);
			expect(h.sessions[0]!.opts).toMatchObject({ readOnly: true, record: true });

			await h.controller.takeover();

			expect(h.navigate).toHaveBeenCalledWith('/machines/m-2/console?record=1');
			expect(h.sessions[0]!.session.disposed).toBe(1);
			expect(h.sessions).toHaveLength(2);
			expect(h.sessions[1]!.opts).toMatchObject({ readOnly: false, record: true });

			h.setUrl('/machines/m-2/console?record=1&protocol=vnc');
			expect(h.sessions[1]!.session.disposed).toBe(1);
			expect(h.sessions).toHaveLength(3);
			expect(h.sessions[2]!.requested).toBe('vnc');
			expect(h.sessions[2]!.opts).toMatchObject({ readOnly: false, record: true });

			h.setUrl('/machines/m-2/console?read_only=true&protocol=vnc');
			expect(h.sessions[2]!.session.disposed).toBe(1);
			expect(h.sessions).toHaveLength(4);
			expect(h.sessions[3]!.requested).toBe('vnc');
			expect(h.sessions[3]!.opts).toMatchObject({ readOnly: true, record: false });
		} finally {
			h.destroy();
		}
	});

	it('keeps creating machines read-only on initial mount without remounting when running, and handles takeover', async () => {
		const h = makeHarness({
			url: '/machines/m-3/console',
			machine: { id: 'm-3', name: 'new-vm', state: 'creating' }
		});
		try {
			expect(h.sessions).toHaveLength(1);
			const first = h.sessions[0]!;
			expect(first.opts.readOnly).toBe(true);
			const retryConflict = first.opts.retryConflict as () => boolean;
			expect(retryConflict()).toBe(true);

			// Transitioning from creating -> running must NOT tear down the active session.
			h.setMachine({ id: 'm-3', name: 'new-vm', state: 'running' });
			expect(h.sessions).toHaveLength(1);
			expect(first.session.disposed).toBe(0);
			expect(retryConflict()).toBe(false);

			// Takeover when no ?watch=1 is in the URL switches the session to interactive cleanly.
			await h.controller.takeover();
			expect(h.navigate).not.toHaveBeenCalled();
			expect(first.session.setReadOnlyCalls).toEqual([false]);
			expect(first.session.readOnly).toBe(false);

			first.session.phase = 'connected';
			h.flush();
			expect(h.focus).toHaveBeenCalledTimes(1);
		} finally {
			h.destroy();
		}
	});

	it('focuses the screen immediately without navigating when already interactive', async () => {
		const h = makeHarness({
			url: '/machines/m-4/console',
			machine: { id: 'm-4', name: 'interactive-vm', state: 'running' }
		});
		try {
			expect(h.sessions).toHaveLength(1);
			expect(h.sessions[0]!.opts.readOnly).toBe(false);

			await h.controller.takeover();

			expect(h.navigate).not.toHaveBeenCalled();
			expect(h.sessions).toHaveLength(1);
			expect(h.sessions[0]!.session.disposed).toBe(0);
			expect(h.focus).toHaveBeenCalledTimes(1);
		} finally {
			h.destroy();
		}
	});
});
