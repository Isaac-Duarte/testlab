// Shared queries. TanStack dedupes, so any component can ask for the same data.
import { createQuery } from '@tanstack/svelte-query';
import { getContext, setContext } from 'svelte';
import { api } from '#lib/api/client.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { User } from '#lib/api/types/User.js';
import { keys } from './query.js';

export function meQuery() {
	return createQuery(() => ({ queryKey: keys.me, queryFn: api.me, staleTime: 5 * 60_000 }));
}

export function usersQuery() {
	return createQuery(() => ({ queryKey: keys.users, queryFn: api.users, staleTime: 60_000 }));
}

/** Host capacity; polled because RAM use moves without events. */
export function capacityQuery() {
	return createQuery(() => ({ queryKey: keys.capacity, queryFn: api.capacity, refetchInterval: 15_000 }));
}

/** Every machine: everyone sees the whole team's (ADR-0002 #2). */
export function machinesQuery(_session?: Session) {
	return createQuery(() => ({
		queryKey: keys.machines,
		queryFn: () => api.machines()
	}));
}

export interface Session {
	readonly me: User;
	readonly isAdmin: boolean;
	/** "Dana Kim" for a user id, falling back to the login. */
	nameOf(userId: string | null | undefined, fallback?: string): string;
	/** The user's own machines out of a list. */
	mine(list: Machine[] | undefined): Machine[];
	/** May this user open and use it: console, start, stop, restart, snapshot (owner, admin, or shared)? */
	canUse(m: Machine): boolean;
	/** May this user delete it, go back to/delete snapshots, rename it, share it (owner or admin)? */
	canManage(m: Machine): boolean;
}

const KEY = Symbol('session');

export function setSession(s: Session) {
	setContext(KEY, s);
}

export function getSession(): Session {
	return getContext<Session>(KEY);
}
