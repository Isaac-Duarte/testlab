// Shared queries. TanStack dedupes, so any component can ask for the same data.
import { createQueries, createQuery, type QueryObserverResult } from '@tanstack/svelte-query';
import { getContext, setContext } from 'svelte';
import { authApi } from '#lib/api/auth.js';
import { api } from '#lib/api/client.js';
import { cuaApi } from '#lib/api/cua.js';
import { groupsApi } from '#lib/api/groups.js';
import { machinesApi } from '#lib/api/machines.js';
import { nodesApi } from '#lib/api/nodes.js';
import { packsApi } from '#lib/api/packs.js';
import { retentionApi } from '#lib/api/retention.js';
import { systemApi } from '#lib/api/system.js';
import { webhooksApi } from '#lib/api/webhooks.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { Role } from '#lib/api/types/Role.js';
import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
import type { User } from '#lib/api/types/User.js';
import { keys, queryClient } from './query.js';

export function authStatusQuery() {
	return createQuery(() => ({
		queryKey: keys.authStatus,
		queryFn: ({ signal }) => authApi.status(signal),
		staleTime: 60_000
	}));
}

export function meQuery() {
	return createQuery(() => ({
		queryKey: keys.me,
		queryFn: ({ signal }) => api.me(signal),
		staleTime: 5 * 60_000
	}));
}

export function mySecurityQuery() {
	return createQuery(() => ({
		queryKey: keys.security,
		queryFn: ({ signal }) => authApi.meSecurity(signal),
		staleTime: 30_000
	}));
}

export function sessionsQuery() {
	return createQuery(() => ({
		queryKey: keys.sessions,
		queryFn: ({ signal }) => authApi.sessions(signal),
		staleTime: 15_000
	}));
}

export function invitesQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.invites,
		queryFn: ({ signal }) => authApi.invites(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

/** Compute nodes in the fleet; polled every 15 s for live status and capacity. */
export function nodesQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.nodes,
		queryFn: ({ signal }) => nodesApi.list(signal),
		refetchInterval: 15_000,
		enabled: enabled()
	}));
}

/** Global node update policy, active/paused fleet rollout, recent update history, and hosted releases. */
export function nodeUpdatePolicyQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.nodeUpdatePolicy,
		queryFn: ({ signal }) => nodesApi.getNodeUpdateOverview(signal),
		refetchInterval: (q) => {
			const r = q.state.data?.rollout;
			return r && (r.state === 'running' || r.state === 'paused') ? 10_000 : 30_000;
		},
		staleTime: 10_000,
		enabled: enabled()
	}));
}

/** Recent telemetry samples for a compute node (polled every 25 s while open). */
export function nodeMetricsQuery(
	id: () => string,
	enabled: () => boolean = () => true,
	limit = 60
) {
	return createQuery(() => {
		const nid = id();
		return {
			queryKey: keys.nodeMetrics(nid, limit),
			queryFn: ({ signal }) => nodesApi.metrics(nid, limit, signal),
			refetchInterval: 25_000,
			staleTime: 15_000,
			enabled: !!nid && enabled()
		};
	});
}

/** Recent CPU/RAM/disk samples for a running machine (polled every 15 s while running). */
export function machineMetricsQuery(
	id: () => string,
	enabled: () => boolean = () => true,
	limit = 60
) {
	return createQuery(() => {
		const mid = id();
		return {
			queryKey: keys.machineMetrics(mid, limit),
			queryFn: ({ signal }) => machinesApi.metrics(mid, limit, signal),
			refetchInterval: 15_000,
			staleTime: 10_000,
			enabled: !!mid && enabled()
		};
	});
}

/** Detailed controller subsystem health checks (admins; polled every 30 s). */
export function systemHealthQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.systemHealth,
		queryFn: ({ signal }) => systemApi.health(signal),
		refetchInterval: 30_000,
		staleTime: 15_000,
		enabled: enabled()
	}));
}

/** Configured outbound alerting webhooks (admin human sessions). */
export function webhooksQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.webhooks,
		queryFn: ({ signal }) => webhooksApi.list(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

/** Recent outbound delivery attempts for one webhook endpoint. */
export function webhookDeliveriesQuery(
	id: () => string,
	enabled: () => boolean = () => true,
	limit = 25
) {
	return createQuery(() => {
		const wid = id();
		return {
			queryKey: keys.webhookDeliveries(wid),
			queryFn: ({ signal }) => webhooksApi.deliveries(wid, limit, signal),
			staleTime: 10_000,
			enabled: !!wid && enabled()
		};
	});
}

/** Automatic data retention and orphan artifact GC policies (admins). */
export function retentionQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.retention,
		queryFn: ({ signal }) => retentionApi.get(signal),
		staleTime: 60_000,
		enabled: enabled()
	}));
}

export function joinTokensQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.joinTokens,
		queryFn: ({ signal }) => nodesApi.joinTokens(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

export function packsQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.packs,
		queryFn: ({ signal }) => packsApi.listPacks(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

/** Shared options for a single software pack manifest, usable with `createQuery` and `createQueries`. */
export function packQueryOptions(id: string) {
	return {
		queryKey: keys.pack(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => packsApi.getPack(id, signal),
		staleTime: 30_000
	};
}

export function packQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const pid = id();
		return {
			...packQueryOptions(pid),
			enabled: !!pid && enabled()
		};
	});
}

export interface PackDetailsResult {
	byId: Record<string, SoftwarePack>;
	isPending: boolean;
	isFetching: boolean;
}

/**
 * Build deduplicated `createQueries` options + combiner for a machine's pack manifests.
 * Shares `keys.pack(id)` cache entries with `packQuery` and scopes `byId` strictly to
 * the currently requested IDs so switching machines never surfaces stale manifests.
 */
export function packDetailsQueryOptions(ids: readonly string[]) {
	const uniqueIds = ids.filter((id, idx, arr) => Boolean(id) && arr.indexOf(id) === idx);
	return {
		queries: uniqueIds.map((id) => packQueryOptions(id)),
		combine: (results: readonly QueryObserverResult<SoftwarePack, Error>[]): PackDetailsResult => {
			const byId: Record<string, SoftwarePack> = {};
			for (let i = 0; i < uniqueIds.length; i++) {
				const id = uniqueIds[i];
				const data = results[i]?.data;
				if (id && data) byId[id] = data;
			}
			return {
				byId,
				isPending: results.some((r) => r.isPending),
				isFetching: results.some((r) => r.isFetching)
			};
		}
	};
}

/** Fetch full manifests for a dynamic list of pack IDs through TanStack Query. */
export function packDetailsQuery(ids: () => readonly string[]) {
	return createQueries(() => packDetailsQueryOptions(ids()));
}

export function packProfilesQuery(
	packId?: () => string | undefined,
	enabled: () => boolean = () => true
) {
	return createQuery(() => {
		const pid = packId ? packId() : undefined;
		return {
			queryKey: keys.packProfiles(pid),
			queryFn: ({ signal }) => packsApi.listProfiles(pid, signal),
			staleTime: 30_000,
			enabled: enabled()
		};
	});
}

export function packProfileQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const pid = id();
		return {
			queryKey: keys.packProfile(pid),
			queryFn: ({ signal }) => packsApi.getProfile(pid, signal),
			staleTime: 30_000,
			enabled: !!pid && enabled()
		};
	});
}

export function machinePacksQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.machinePacks(id()),
		queryFn: ({ signal }) => packsApi.listMachinePacks(id(), signal),
		staleTime: 10_000,
		enabled: !!id() && enabled()
	}));
}

export function runbooksQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.runbooks,
		queryFn: ({ signal }) => packsApi.listRunbooks(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

export function runbookQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const rid = id();
		return {
			queryKey: keys.runbook(rid),
			queryFn: ({ signal }) => packsApi.getRunbook(rid, signal),
			staleTime: 30_000,
			enabled: !!rid && enabled()
		};
	});
}

/** The signed-in user's scoped Bearer API tokens (human sessions only). */
export function tokensQuery() {
	return createQuery(() => ({
		queryKey: keys.tokens,
		queryFn: ({ signal }) => api.tokens(signal),
		staleTime: 30_000
	}));
}

export function usersQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.users,
		queryFn: ({ signal }) => api.users(signal),
		staleTime: 60_000,
		enabled: enabled()
	}));
}

/** Compact active user directory for sharing pickers (available to all authenticated users). */
export function userDirectoryQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.userDirectory,
		queryFn: ({ signal }) => api.userDirectory(signal),
		staleTime: 60_000,
		enabled: enabled()
	}));
}

/** Project/team groups visible to the signed-in user (admins see all). */
export function groupsQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.groups,
		queryFn: ({ signal }) => groupsApi.list(signal),
		staleTime: 30_000,
		enabled: enabled()
	}));
}

/** Members of a specific group. */
export function groupMembersQuery(groupId: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const gid = groupId();
		return {
			queryKey: keys.groupMembers(gid),
			queryFn: ({ signal }) => groupsApi.members(gid, signal),
			staleTime: 15_000,
			enabled: !!gid && enabled()
		};
	});
}

/** Host capacity; polled because RAM use moves without events. */
export function capacityQuery() {
	return createQuery(() => ({
		queryKey: keys.capacity,
		queryFn: ({ signal }) => api.capacity(signal),
		refetchInterval: 15_000
	}));
}

/** Expiry and idle auto-stop settings (rarely change; a change resyncs every client). */
export function lifecycleQuery() {
	return createQuery(() => ({
		queryKey: keys.lifecycle,
		queryFn: ({ signal }) => api.lifecycle(signal),
		staleTime: 5 * 60_000
	}));
}

/** What can be created and why not. Image jobs refresh it (apply-event); this is the backup. */
export function teamSettingsQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.teamSettings,
		queryFn: ({ signal }) => api.teamSettings(signal),
		staleTime: 5 * 60_000,
		enabled: enabled()
	}));
}

export function networkOptionsQuery() {
	return createQuery(() => ({
		queryKey: keys.networkOptions,
		queryFn: ({ signal }) => api.networkOptions(signal),
		staleTime: 5 * 60_000
	}));
}

export function catalogQuery(enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: keys.catalog,
		queryFn: ({ signal }) => api.catalog(signal),
		staleTime: 60_000,
		enabled: enabled()
	}));
}

export function jobLogQuery(
	id: () => string | undefined,
	limit: number | (() => number),
	enabled: () => boolean = () => true
) {
	return createQuery(() => {
		const jid = id();
		const lim = typeof limit === 'function' ? limit() : limit;
		return {
			queryKey: keys.jobLog(jid ?? ''),
			queryFn: ({ signal }) => api.jobLog(jid!, { limit: lim }, signal),
			enabled: !!jid && enabled(),
			placeholderData: (prev) => prev
		};
	});
}

/**
 * The image library. Polled while something is pending: members don't get admins' job
 * events, and an admin's other tab may have started it.
 */
export function imagesQuery() {
	return createQuery(() => ({
		queryKey: keys.images,
		queryFn: ({ signal }) => api.images(signal),
		refetchInterval: (q) => (q.state.data?.some((i) => i.state === 'pending') ? 10_000 : false)
	}));
}

/** Every machine: everyone sees the whole team's. Polls every 15 s while any machine runs so live stats stay fresh. */
export function machinesQuery() {
	return createQuery(() => ({
		queryKey: keys.machines,
		queryFn: ({ signal }) => api.machines({ all: false }, signal),
		refetchInterval: (q) => (q.state.data?.some((m) => m.state === 'running') ? 15_000 : false)
	}));
}

/** Shared options for a single machine, usable with `createQuery` and `fetchQuery`. */
export function machineQueryOptions(id: string) {
	return {
		queryKey: keys.machine(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => api.machine(id, signal)
	};
}

/** Single machine detail; optionally seeds initial data from the machines list cache. */
export function machineQuery(
	id: () => string,
	opts?: { enabled?: () => boolean; useListInitialData?: boolean }
) {
	return createQuery(() => {
		const mid = id();
		return {
			...machineQueryOptions(mid),
			...(opts?.useListInitialData
				? {
						initialData: () =>
							queryClient.getQueryData<Machine[]>(keys.machines)?.find((m) => m.id === mid),
						initialDataUpdatedAt: () => queryClient.getQueryState(keys.machines)?.dataUpdatedAt
					}
				: {}),
			refetchInterval: (q: { state: { data?: Machine } }) =>
				q.state.data?.state === 'running' ? 15_000 : false,
			enabled: !!mid && (opts?.enabled ? opts.enabled() : true)
		};
	});
}

/** Shared options for a machine's snapshots, usable with `createQuery` and `fetchQuery`. */
export function snapshotsQueryOptions(id: string) {
	return {
		queryKey: keys.snapshots(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => api.snapshots(id, signal)
	};
}

export function snapshotsQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => ({
		...snapshotsQueryOptions(id()),
		enabled: !!id() && enabled()
	}));
}

/** Recorded browser console sessions for one machine (newest first). */
export function recordingsQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const mid = id();
		return {
			queryKey: keys.recordings(mid),
			queryFn: ({ signal }: { signal: AbortSignal }) => api.recordings(mid, signal),
			refetchInterval: (q: { state: { data?: { ended_at: string | null }[] } }) =>
				q.state.data?.some((r) => r.ended_at === null) ? 5_000 : false,
			enabled: !!mid && enabled()
		};
	});
}

/** Active HITL takeover / approval pause state for a machine (polled while running). */
export function machineHitlQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => {
		const mid = id();
		return {
			queryKey: keys.machineHitl(mid),
			queryFn: ({ signal }: { signal: AbortSignal }) => cuaApi.getMachineHitl(mid, signal),
			refetchInterval: 5_000,
			staleTime: 2_000,
			enabled: !!mid && enabled()
		};
	});
}

/** Chronological trajectory events synchronized with a `.guac` recording. */
export function recordingTrajectoryQuery(
	recordingId: () => string,
	enabled: () => boolean = () => true
) {
	return createQuery(() => {
		const rid = recordingId();
		return {
			queryKey: keys.recordingTrajectory(rid),
			queryFn: ({ signal }: { signal: AbortSignal }) =>
				cuaApi.getRecordingTrajectory(rid, undefined, signal),
			staleTime: 60_000,
			enabled: !!rid && enabled()
		};
	});
}

/** Admin audit log (newest first). */
export function auditQuery(enabled: () => boolean, limit = 500) {
	return createQuery(() => ({
		queryKey: keys.audit(),
		queryFn: ({ signal }) => api.audit({ limit }, signal),
		enabled: enabled()
	}));
}

export interface Session {
	readonly me: User;
	readonly role: Role;
	readonly isAdmin: boolean;
	readonly isOperator: boolean;
	/** Admin or Operator: can manage nodes, images, global software, alerts, and system health. */
	readonly canManageInfra: boolean;
	readonly isViewer: boolean;
	/** Any non-Viewer role: can create/control machines and author personal software. */
	readonly canWriteMachines: boolean;
	/** "Dana Kim" for a user id, falling back to the login. */
	nameOf(userId: string | null | undefined, fallback?: string): string;
	/** "Dana Kim" for a login, falling back to the login itself. */
	nameOfLogin(login: string): string;
	/** The user's own machines out of a list. */
	mine(list: Machine[] | undefined): Machine[];
	/** May this user control the machine (start, stop, interactive console, snapshot)? */
	canUse(m: Machine): boolean;
	/** May this user watch the console in read-only mode? */
	canViewConsole(m: Machine): boolean;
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
