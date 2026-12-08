// TanStack Query: one client, one place for cache keys.
import { QueryClient } from '@tanstack/svelte-query';
import { LabApiError } from '#lib/api/client.js';

export const keys = {
	me: ['me'] as const,
	users: ['users'] as const,
	capacity: ['capacity'] as const,
	/** The machines this user can see (admins: every machine). */
	machines: ['machines'] as const,
	machine: (id: string) => ['machine', id] as const,
	snapshots: (id: string) => ['snapshots', id] as const,
	machineJobs: (id: string) => ['jobs', id] as const,
	audit: (targetId?: string) => ['audit', targetId ?? 'all'] as const
};

export function createQueryClient() {
	return new QueryClient({
		defaultOptions: {
			queries: {
				// SSE keeps the important caches fresh; refetch on focus catches anything missed.
				staleTime: 30_000,
				refetchOnWindowFocus: true,
				retry: (count, err) => {
					// Don't retry answers that won't change: not found, forbidden, invalid, signed out.
					if (err instanceof LabApiError && err.status >= 400 && err.status < 500) return false;
					return count < 2;
				}
			}
		}
	});
}

export const queryClient = createQueryClient();
