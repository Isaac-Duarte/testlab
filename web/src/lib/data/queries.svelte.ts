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
	return createQuery(() => ({
		queryKey: keys.capacity,
		queryFn: api.capacity,
		refetchInterval: 15_000
	}));
}

/** Expiry and idle auto-stop settings (rarely change; a change resyncs every client). */
export function lifecycleQuery() {
	return createQuery(() => ({
		queryKey: keys.lifecycle,
		queryFn: api.lifecycle,
		staleTime: 5 * 60_000
	}));
}

/** What can be created and why not. Image jobs refresh it (apply-event); this is the backup. */
export function teamSettingsQuery() {
	return createQuery(() => ({
		queryKey: keys.teamSettings,
		queryFn: api.teamSettings,
		staleTime: 5 * 60_000
	}));
}

export function networkOptionsQuery() {
	return createQuery(() => ({
		queryKey: keys.networkOptions,
		queryFn: api.networkOptions,
		staleTime: 5 * 60_000
	}));
}

export function catalogQuery() {
	return createQuery(() => ({ queryKey: keys.catalog, queryFn: api.catalog, staleTime: 60_000 }));
}

/**
 * The image library. Polled while something is pending: members don't get admins' job
 * events, and an admin's other tab may have started it.
 */
export function imagesQuery() {
	return createQuery(() => ({
		queryKey: keys.images,
		queryFn: api.images,
		refetchInterval: (q) => (q.state.data?.some((i) => i.state === 'pending') ? 10_000 : false)
	}));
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
	/** "Dana Kim" for a login, falling back to the login itself. */
	nameOfLogin(login: string): string;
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
