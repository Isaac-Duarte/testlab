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

type Enabled = () => boolean;
const ALWAYS: Enabled = () => true;

function simpleQuery<T>(
	queryKey: readonly unknown[],
	fn: (signal: AbortSignal) => Promise<T>,
	opts: {
		staleTime?: number;
		refetchInterval?: number | ((q: { state: { data?: T } }) => number | false);
		enabled?: Enabled;
	} = {}
) {
	return createQuery(() => ({
		queryKey,
		queryFn: ({ signal }) => fn(signal),
		...(opts.staleTime !== undefined ? { staleTime: opts.staleTime } : {}),
		...(opts.refetchInterval !== undefined ? { refetchInterval: opts.refetchInterval } : {}),
		...(opts.enabled ? { enabled: opts.enabled() } : {})
	}));
}

function idQuery<T>(
	id: () => string,
	key: (id: string) => readonly unknown[],
	fn: (id: string, signal: AbortSignal) => Promise<T>,
	opts: {
		staleTime?: number;
		refetchInterval?: number | ((q: { state: { data?: T } }) => number | false);
		enabled?: Enabled;
	} = {}
) {
	return createQuery(() => {
		const v = id();
		return {
			queryKey: key(v),
			queryFn: ({ signal }) => fn(v, signal),
			...(opts.staleTime !== undefined ? { staleTime: opts.staleTime } : {}),
			...(opts.refetchInterval !== undefined ? { refetchInterval: opts.refetchInterval } : {}),
			enabled: !!v && (opts.enabled ? opts.enabled() : true)
		};
	});
}

export const authStatusQuery = () =>
	simpleQuery(keys.authStatus, authApi.status, { staleTime: 60_000 });
export const meQuery = () => simpleQuery(keys.me, api.me, { staleTime: 5 * 60_000 });
export const mySecurityQuery = () =>
	simpleQuery(keys.security, authApi.meSecurity, { staleTime: 30_000 });
export const sessionsQuery = () =>
	simpleQuery(keys.sessions, authApi.sessions, { staleTime: 15_000 });
export const invitesQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.invites, authApi.invites, { staleTime: 30_000, enabled });
export const nodesQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.nodes, nodesApi.list, { refetchInterval: 15_000, enabled });
export const nodeUpdatePolicyQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.nodeUpdatePolicy, nodesApi.getNodeUpdateOverview, {
		staleTime: 10_000,
		enabled,
		refetchInterval: (q) => {
			const r = q.state.data?.rollout;
			return r && (r.state === 'running' || r.state === 'paused') ? 10_000 : 30_000;
		}
	});
export const nodeMetricsQuery = (id: () => string, enabled: Enabled = ALWAYS, limit = 60) =>
	idQuery(
		id,
		(nid) => keys.nodeMetrics(nid, limit),
		(nid, s) => nodesApi.metrics(nid, limit, s),
		{
			refetchInterval: 25_000,
			staleTime: 15_000,
			enabled
		}
	);
export const machineMetricsQuery = (id: () => string, enabled: Enabled = ALWAYS, limit = 60) =>
	idQuery(
		id,
		(mid) => keys.machineMetrics(mid, limit),
		(mid, s) => machinesApi.metrics(mid, limit, s),
		{ refetchInterval: 15_000, staleTime: 10_000, enabled }
	);
export const systemHealthQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.systemHealth, systemApi.health, {
		refetchInterval: 30_000,
		staleTime: 15_000,
		enabled
	});
export const webhooksQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.webhooks, webhooksApi.list, { staleTime: 30_000, enabled });
export const webhookDeliveriesQuery = (id: () => string, enabled: Enabled = ALWAYS, limit = 25) =>
	idQuery(id, keys.webhookDeliveries, (wid, s) => webhooksApi.deliveries(wid, limit, s), {
		staleTime: 10_000,
		enabled
	});
export const retentionQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.retention, retentionApi.get, { staleTime: 60_000, enabled });
export const joinTokensQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.joinTokens, nodesApi.joinTokens, { staleTime: 30_000, enabled });
export const packsQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.packs, packsApi.listPacks, { staleTime: 30_000, enabled });

export function packQueryOptions(id: string) {
	return {
		queryKey: keys.pack(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => packsApi.getPack(id, signal),
		staleTime: 30_000
	};
}

export const packQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.pack, packsApi.getPack, { staleTime: 30_000, enabled });

export interface PackDetailsResult {
	byId: Record<string, SoftwarePack>;
	isPending: boolean;
	isFetching: boolean;
}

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

export const packDetailsQuery = (ids: () => readonly string[]) =>
	createQueries(() => packDetailsQueryOptions(ids()));

export function packProfilesQuery(packId?: () => string | undefined, enabled: Enabled = ALWAYS) {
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

export const packProfileQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.packProfile, packsApi.getProfile, { staleTime: 30_000, enabled });
export const machinePacksQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.machinePacks, packsApi.listMachinePacks, { staleTime: 10_000, enabled });
export const runbooksQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.runbooks, packsApi.listRunbooks, { staleTime: 30_000, enabled });
export const runbookQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.runbook, packsApi.getRunbook, { staleTime: 30_000, enabled });
export const tokensQuery = () => simpleQuery(keys.tokens, api.tokens, { staleTime: 30_000 });
export const usersQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.users, api.users, { staleTime: 60_000, enabled });
export const userDirectoryQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.userDirectory, api.userDirectory, { staleTime: 60_000, enabled });
export const groupsQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.groups, groupsApi.list, { staleTime: 30_000, enabled });
export const groupMembersQuery = (groupId: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(groupId, keys.groupMembers, groupsApi.members, { staleTime: 15_000, enabled });
export const capacityQuery = () =>
	simpleQuery(keys.capacity, api.capacity, { refetchInterval: 15_000 });
export const lifecycleQuery = () =>
	simpleQuery(keys.lifecycle, api.lifecycle, { staleTime: 5 * 60_000 });
export const teamSettingsQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.teamSettings, api.teamSettings, { staleTime: 5 * 60_000, enabled });
export const networkOptionsQuery = () =>
	simpleQuery(keys.networkOptions, api.networkOptions, { staleTime: 5 * 60_000 });
export const thermalPresetsQuery = () =>
	simpleQuery(keys.thermalPresets, api.thermalPresets, { staleTime: 5 * 60_000 });
export const machineThermalQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.machineThermal, api.getThermal, { staleTime: 10_000, enabled });
export const batteryPresetsQuery = () =>
	simpleQuery(keys.batteryPresets, api.getBatteryPresets, { staleTime: 5 * 60_000 });
export const machineBatteryQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.machineBattery, api.getBattery, { staleTime: 10_000, enabled });
export const wifiAdaptersQuery = () =>
	simpleQuery(keys.wifiAdapters, api.getWifiAdapters, { staleTime: 15_000 });
export const machineWifiQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.machineWifi, api.getWifi, { staleTime: 10_000, enabled });
export const catalogQuery = (enabled: Enabled = ALWAYS) =>
	simpleQuery(keys.catalog, api.catalog, { staleTime: 60_000, enabled });

export function jobLogQuery(
	id: () => string | undefined,
	limit: number | (() => number),
	enabled: Enabled = ALWAYS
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

export const imagesQuery = () =>
	simpleQuery(keys.images, api.images, {
		refetchInterval: (q) => (q.state.data?.some((i) => i.state === 'pending') ? 10_000 : false)
	});

export const machinesQuery = () =>
	simpleQuery(keys.machines, (signal) => api.machines({ all: false }, signal), {
		refetchInterval: (q) => (q.state.data?.some((m) => m.state === 'running') ? 15_000 : false)
	});

export function machineQueryOptions(id: string) {
	return {
		queryKey: keys.machine(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => api.machine(id, signal)
	};
}

export function machineQuery(
	id: () => string,
	opts?: { enabled?: Enabled; useListInitialData?: boolean }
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

export function snapshotsQueryOptions(id: string) {
	return {
		queryKey: keys.snapshots(id),
		queryFn: ({ signal }: { signal: AbortSignal }) => api.snapshots(id, signal)
	};
}

export const snapshotsQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.snapshots, api.snapshots, { enabled });

export const recordingsQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.recordings, api.recordings, {
		enabled,
		refetchInterval: (q) => (q.state.data?.some((r) => r.ended_at === null) ? 5_000 : false)
	});

export const machineHitlQuery = (id: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(id, keys.machineHitl, cuaApi.getMachineHitl, {
		refetchInterval: 5_000,
		staleTime: 2_000,
		enabled
	});

export const recordingTrajectoryQuery = (recordingId: () => string, enabled: Enabled = ALWAYS) =>
	idQuery(
		recordingId,
		keys.recordingTrajectory,
		(rid, s) => cuaApi.getRecordingTrajectory(rid, undefined, s),
		{ staleTime: 60_000, enabled }
	);

export const auditQuery = (enabled: Enabled, limit = 500) =>
	simpleQuery(keys.audit(), (signal) => api.audit({ limit }, signal), { enabled });

export interface Session {
	readonly me: User;
	readonly role: Role;
	readonly isAdmin: boolean;
	readonly isOperator: boolean;
	readonly canManageInfra: boolean;
	readonly isViewer: boolean;
	readonly canWriteMachines: boolean;
	nameOf(userId: string | null | undefined, fallback?: string): string;
	nameOfLogin(login: string): string;
	mine(list: Machine[] | undefined): Machine[];
	canUse(m: Machine): boolean;
	canViewConsole(m: Machine): boolean;
	canManage(m: Machine): boolean;
}

const KEY = Symbol('session');

export function setSession(s: Session) {
	setContext(KEY, s);
}

export function getSession(): Session {
	return getContext<Session>(KEY);
}
