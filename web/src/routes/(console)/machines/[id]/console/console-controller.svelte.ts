// Reactive console session controller for the machine console route.
// Tracks URL search params (`protocol`, `watch` / `read_only`, `record`) outside `untrack`
// so navigating out of read-only watch mode (e.g. HITL takeover) tears down the old
// ConsoleSession and mounts a fresh interactive one without reconnecting on unrelated polls.
import { untrack } from 'svelte';
import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
import type { Machine } from '#lib/api/types/Machine.js';
import { ConsoleSession, type ConsoleSessionOptions } from '#lib/console/session.svelte.js';

export interface ConsoleSessionLike {
	readonly phase: ConsoleSession['phase'];
	readonly readOnly: boolean;
	mount(host: HTMLElement): () => void;
	setReadOnly(readOnly: boolean): void;
}

export type ConsoleSessionFactory<S extends ConsoleSessionLike = ConsoleSession> = (
	machineId: string,
	machineName: string,
	requested: ConsoleProtocol | undefined,
	idleTimeoutMs: number | undefined,
	opts: ConsoleSessionOptions
) => S;

export type SearchParamsLike = Pick<URLSearchParams, 'get' | 'entries'>;

export interface ConsoleControllerDeps<S extends ConsoleSessionLike = ConsoleSession> {
	getHost: () => HTMLElement | undefined;
	getMachine: () => Pick<Machine, 'id' | 'name' | 'state'> | undefined;
	getUrl: () => { readonly searchParams: SearchParamsLike };
	navigate: (url: string) => Promise<void> | void;
	forceReadOnly?: () => boolean;
	createSession?: ConsoleSessionFactory<S>;
}

/** Build the interactive console URL for a machine by stripping `watch` and `read_only`. */
export function interactiveConsoleUrl(machineId: string, searchParams: SearchParamsLike): string {
	const kept: string[] = [];
	for (const [key, value] of searchParams.entries()) {
		if (key === 'watch' || key === 'read_only') continue;
		kept.push(`${encodeURIComponent(key)}=${encodeURIComponent(value)}`);
	}
	const qs = kept.join('&');
	return `/machines/${encodeURIComponent(machineId)}/console${qs ? `?${qs}` : ''}`;
}

const defaultCreateSession: ConsoleSessionFactory<ConsoleSession> = (
	machineId,
	machineName,
	requested,
	idleTimeoutMs,
	opts
) => new ConsoleSession(machineId, machineName, requested, idleTimeoutMs, opts);

export function createConsoleController<S extends ConsoleSessionLike = ConsoleSession>(
	deps: ConsoleControllerDeps<S>
) {
	const makeSession: ConsoleSessionFactory<S> =
		deps.createSession ?? (defaultCreateSession as unknown as ConsoleSessionFactory<S>);

	let session = $state.raw<S | null>(null);
	let pendingTakeoverFocus = $state(false);

	const readyId = $derived(deps.getMachine()?.id ?? '');
	const requestedProtocol = $derived(
		(deps.getUrl().searchParams.get('protocol') as ConsoleProtocol | null) ?? undefined
	);
	const readOnlyParam = $derived(
		deps.getUrl().searchParams.get('watch') === '1' ||
			deps.getUrl().searchParams.get('read_only') === '1' ||
			deps.getUrl().searchParams.get('read_only') === 'true'
	);
	const forcedReadOnly = $derived(deps.forceReadOnly?.() ?? false);
	const recordParam = $derived(
		deps.getUrl().searchParams.get('record') === '1' ||
			deps.getUrl().searchParams.get('record') === 'true'
	);

	// Mount once the screen container and machine ID are ready; dispose and remount on
	// unmount, machine change, or console URL option changes (protocol, read-only, record).
	$effect(() => {
		const el = deps.getHost();
		const machineId = readyId;
		const requested = requestedProtocol;
		const readOnlyFromUrl = readOnlyParam;
		const mustReadOnly = forcedReadOnly;
		const record = recordParam && !mustReadOnly;
		if (!el || !machineId) return;
		const stop = untrack(() => {
			const m = deps.getMachine();
			const name = m?.name ?? machineId;
			const readOnly = readOnlyFromUrl || mustReadOnly || m?.state === 'creating';
			const s = makeSession(machineId, name, requested, undefined, {
				readOnly,
				record,
				retryConflict: () => {
					const state = deps.getMachine()?.state;
					return state === 'creating' || state === 'starting';
				}
			});
			session = s;
			return s.mount(el);
		});
		return () => {
			stop();
			session = null;
		};
	});

	// After a read-only HITL takeover triggers a reconnect, focus the screen once it is
	// interactive and connected so keystrokes go straight to the machine.
	$effect(() => {
		if (!pendingTakeoverFocus) return;
		const el = deps.getHost();
		const s = session;
		const phase = s?.phase;
		if (el && s && !s.readOnly && phase === 'connected') {
			pendingTakeoverFocus = false;
			el.focus();
		} else if (phase === 'failed' || phase === 'closed' || phase === 'lost' || phase === 'idle') {
			pendingTakeoverFocus = false;
		}
	});

	async function takeover() {
		const m = deps.getMachine();
		if (!m || forcedReadOnly) return;
		if (session?.readOnly) {
			pendingTakeoverFocus = true;
			if (readOnlyParam) {
				await deps.navigate(interactiveConsoleUrl(m.id, deps.getUrl().searchParams));
			} else {
				// Console opened read-only while the machine was still creating (no ?watch=1 in URL).
				session.setReadOnly(false);
			}
		} else {
			deps.getHost()?.focus();
		}
	}

	return {
		get session() {
			return session;
		},
		get requestedProtocol() {
			return requestedProtocol;
		},
		get readOnlyParam() {
			return readOnlyParam;
		},
		get recordParam() {
			return recordParam;
		},
		takeover
	};
}
