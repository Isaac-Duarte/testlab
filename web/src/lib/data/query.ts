// TanStack Query: one client, one place for cache keys.
import { QueryClient } from '@tanstack/svelte-query';
import { LabApiError } from '#lib/api/client.js';

export const keys = {
	authStatus: ['auth-status'] as const,
	me: ['me'] as const,
	security: ['me-security'] as const,
	sessions: ['auth-sessions'] as const,
	invites: ['auth-invites'] as const,
	tokens: ['tokens'] as const,
	users: ['users'] as const,
	userDirectory: ['user-directory'] as const,
	groups: ['groups'] as const,
	groupMembers: (id: string) => ['group-members', id] as const,
	capacity: ['capacity'] as const,
	systemHealth: ['system-health'] as const,
	nodes: ['nodes'] as const,
	nodeUpdatePolicy: ['node-update-policy'] as const,
	nodeMetrics: (id: string, limit?: number) =>
		limit !== undefined ? (['node-metrics', id, limit] as const) : (['node-metrics', id] as const),
	joinTokens: ['node-join-tokens'] as const,
	/** `GET /api/host/lifecycle`: expiry on/off, idle stop hours. */
	lifecycle: ['lifecycle'] as const,
	/** `GET /api/host/retention`: automatic pruning retention periods and orphan GC. */
	retention: ['retention'] as const,
	/** `GET /api/webhooks`: configured outbound alerting webhooks. */
	webhooks: ['webhooks'] as const,
	webhookDeliveries: (id: string) => ['webhook-deliveries', id] as const,
	/** `GET /api/team/settings`: default quota for new members, audit log retention. */
	teamSettings: ['team-settings'] as const,
	/** The machines this user can see (admins: every machine). */
	machines: ['machines'] as const,
	machine: (id: string) => ['machine', id] as const,
	machineMetrics: (id: string, limit?: number) =>
		limit !== undefined
			? (['machine-metrics', id, limit] as const)
			: (['machine-metrics', id] as const),
	machineMedia: (id: string) => ['machine-media', id] as const,
	machineThermal: (id: string) => ['machine-thermal', id] as const,
	machineBattery: (id: string) => ['machine-battery', id] as const,
	machineWifi: (id: string) => ['machine-wifi', id] as const,
	machinePacks: (id: string) => ['machine-packs', id] as const,
	snapshots: (id: string) => ['snapshots', id] as const,
	recordings: (id: string) => ['recordings', id] as const,
	machineHitl: (id: string) => ['machine-hitl', id] as const,
	recordingTrajectory: (id: string) => ['recording-trajectory', id] as const,
	machineJobs: (id: string) => ['jobs', id] as const,
	machineJobsPage: (id: string, limit: number, offset: number) =>
		['jobs', id, { limit, offset }] as const,
	job: (id: string) => ['job', id] as const,
	jobLog: (id: string) => ['job-log', id] as const,
	audit: (targetId?: string) => ['audit', targetId ?? 'all'] as const,
	machineAuditPage: (id: string, limit: number, offset: number) =>
		['audit', id, { limit, offset }] as const,
	/** `GET /api/catalog`: what can be created, and why not. */
	catalog: ['catalog'] as const,
	/** `GET /api/images`: the image library. */
	images: ['images'] as const,
	/** `GET /api/network-conditions`: presets and what this host can apply. */
	networkOptions: ['network-options'] as const,
	/** `GET /api/thermal-presets`: built-in virtual thermal presets and cluster availability. */
	thermalPresets: ['thermal-presets'] as const,
	/** `GET /api/battery-presets`: built-in virtual battery presets and cluster availability. */
	batteryPresets: ['battery-presets'] as const,
	/** `GET /api/wifi-adapters`: physical USB Wi-Fi adapters and lease availability. */
	wifiAdapters: ['wifi-adapters'] as const,
	packs: ['packs'] as const,
	pack: (id: string) => ['pack', id] as const,
	packProfiles: (packId?: string) =>
		packId ? (['pack-profiles', packId] as const) : (['pack-profiles'] as const),
	packProfile: (id: string) => ['pack-profile', id] as const,
	runbooks: ['runbooks'] as const,
	runbook: (id: string) => ['runbook', id] as const
};

export function createQueryClient() {
	return new QueryClient({
		defaultOptions: {
			queries: {
				// SSE keeps the important caches fresh; refetch on focus catches anything missed.
				staleTime: 30_000,
				// Re-render on any change, not only on the properties read so far. With tracked
				// props, `!a.data || !b.data` never reads b.data while a is loading, so b's
				// result arriving first is never delivered and the page stays on "Loading".
				notifyOnChangeProps: 'all',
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
