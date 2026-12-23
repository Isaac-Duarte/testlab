// The SSE reducer: one `/api/events` message → cache patches. Pure apart from the QueryClient
// it is given, so it is unit-tested with a real QueryClient.
import type { QueryClient } from '@tanstack/svelte-query';
import type { Event } from '#lib/api/types/Event.js';
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { Job } from '#lib/api/types/Job.js';
import type { JobsPage } from '#lib/api/types/JobsPage.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { NodeUpdateOverview } from '#lib/api/types/NodeUpdateOverview.js';
import { PACK_JOB_KINDS } from '#lib/domain/packs.js';
import { keys } from './query.js';

type WithId = { id: string };

/** Replace the item with the same id, or add it (at the front when `prepend`). */
export function upsertById<T extends WithId>(
	list: T[] | undefined,
	item: T,
	prepend = false
): T[] | undefined {
	if (!list) return list;
	const i = list.findIndex((x) => x.id === item.id);
	if (i === -1) return prepend ? [item, ...list] : [...list, item];
	const next = list.slice();
	next[i] = item;
	return next;
}

export function removeById<T extends WithId>(list: T[] | undefined, id: string): T[] | undefined {
	if (!list) return list;
	const next = list.filter((x) => x.id !== id);
	return next.length === list.length ? list : next;
}

/** Newer wins; equal timestamps take the incoming one (states only move forward). */
export function isNewerJob(incoming: Job, existing: Job | undefined): boolean {
	return !existing || incoming.updated_at >= existing.updated_at;
}

const SNAPSHOT_JOBS = new Set<Job['kind']>([
	'snapshot',
	'revert',
	'delete_snapshot',
	'archive_machine',
	'restore_machine',
	'make_image'
]);
/** Jobs that move files between the host's disks or change allocated size: capacity changes. */
const STORAGE_JOBS = new Set<Job['kind']>([
	'archive_machine',
	'restore_machine',
	'backup_image',
	'restore_image',
	'make_image',
	'resize_machine'
]);
/** Jobs that change the image library, and so what can be created. */
export const IMAGE_JOBS = new Set<Job['kind']>([
	'download_image',
	'build_golden',
	'backup_image',
	'restore_image',
	'make_image'
]);
const TERMINAL = new Set<Job['state']>(['succeeded', 'failed', 'cancelled']);

function patchMachineJobPages(qc: QueryClient, mid: string, job: Job): void {
	const cached = qc.getQueriesData<JobsPage>({ queryKey: keys.machineJobs(mid) });
	if (cached.length === 0) return;

	const existsAnywhere = cached.some(([, page]) => page?.items.some((j) => j.id === job.id));
	if (existsAnywhere) {
		qc.setQueriesData<JobsPage>({ queryKey: keys.machineJobs(mid) }, (page) => {
			if (!page) return page;
			const existing = page.items.find((j) => j.id === job.id);
			if (!existing || !isNewerJob(job, existing)) return page;
			return { ...page, items: upsertById(page.items, job) ?? page.items };
		});
		return;
	}

	let patchedFirstPage = false;
	let hasLaterPage = false;
	for (const [queryKey, page] of cached) {
		if (!page) continue;
		if (page.offset === 0) {
			const nextItems = [job, ...page.items].slice(0, page.limit);
			const total = page.total + 1;
			qc.setQueryData<JobsPage>(queryKey, {
				...page,
				items: nextItems,
				total,
				has_more: nextItems.length < total
			});
			patchedFirstPage = true;
		} else {
			hasLaterPage = true;
		}
	}

	// Non-first pages shifted by 1 when a brand-new job arrives. If page 1 isn't cached,
	// skip invalidating on every running progress tick; refresh on queued/terminal transitions.
	if (hasLaterPage && (patchedFirstPage || job.state === 'queued' || TERMINAL.has(job.state))) {
		void qc.invalidateQueries({
			queryKey: keys.machineJobs(mid),
			predicate: (q) => {
				const params = q.queryKey[2] as { offset?: number } | undefined;
				return (params?.offset ?? 0) > 0;
			}
		});
	}
}

export interface EventSinks {
	/** Feed the global jobs store. */
	job?(job: Job): void;
	/** A machine was deleted (detail pages show "was deleted" instead of an error). */
	machineDeleted?(id: string): void;
	/** The server says we missed events: reload everything. */
	resync?(): void;
}

export function applyEvent(qc: QueryClient, ev: Event, sinks: EventSinks = {}): void {
	switch (ev.type) {
		case 'machine': {
			const m = ev.data;
			const before =
				qc.getQueryData<Machine>(keys.machine(m.id)) ??
				qc.getQueryData<Machine[]>(keys.machines)?.find((x) => x.id === m.id);
			qc.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, m));
			qc.setQueryData<Machine>(keys.machine(m.id), m);
			if (before && JSON.stringify(before.battery) !== JSON.stringify(m.battery)) {
				void qc.invalidateQueries({ queryKey: keys.machineBattery(m.id) });
			}
			if (before && JSON.stringify(before.wifi) !== JSON.stringify(m.wifi)) {
				void qc.invalidateQueries({ queryKey: keys.machineWifi(m.id) });
				void qc.invalidateQueries({ queryKey: keys.wifiAdapters });
			}
			// RAM in use changes with power state or resized resources.
			if (
				!before ||
				before.state !== m.state ||
				before.resources.vcpus !== m.resources.vcpus ||
				before.resources.memory_mib !== m.resources.memory_mib ||
				before.resources.disk_gib !== m.resources.disk_gib
			)
				void qc.invalidateQueries({ queryKey: keys.capacity });
			break;
		}
		case 'machine_deleted': {
			const { id } = ev.data;
			qc.setQueryData<Machine[]>(keys.machines, (list) => removeById(list, id));
			qc.removeQueries({ queryKey: keys.snapshots(id) });
			qc.removeQueries({ queryKey: keys.recordings(id) });
			qc.removeQueries({ queryKey: keys.machinePacks(id) });
			qc.removeQueries({ queryKey: keys.machineBattery(id) });
			qc.removeQueries({ queryKey: keys.machineThermal(id) });
			qc.removeQueries({ queryKey: keys.machineWifi(id) });
			void qc.invalidateQueries({ queryKey: keys.wifiAdapters });
			qc.removeQueries({ queryKey: keys.machineHitl(id) });
			qc.removeQueries({ queryKey: ['machine-metrics', id] });
			qc.removeQueries({ queryKey: keys.machineJobs(id) });
			qc.removeQueries({ queryKey: keys.audit(id) });
			sinks.machineDeleted?.(id);
			void qc.invalidateQueries({ queryKey: keys.capacity });
			break;
		}
		case 'job': {
			const job = ev.data;
			sinks.job?.(job);
			if (STORAGE_JOBS.has(job.kind) && TERMINAL.has(job.state))
				void qc.invalidateQueries({ queryKey: keys.capacity });
			if (IMAGE_JOBS.has(job.kind)) {
				// The library's rows follow their job; a finished one changes what can be created.
				const known = qc.getQueryData<Job>(keys.job(job.id));
				if (!known || known.state !== job.state || TERMINAL.has(job.state)) {
					void qc.invalidateQueries({ queryKey: keys.images });
					void qc.invalidateQueries({ queryKey: keys.catalog });
				}
				qc.setQueryData<Job>(keys.job(job.id), job);
			}
			if (job.kind === 'update_node') {
				const known = qc.getQueryData<Job>(keys.job(job.id));
				if (!known || known.state !== job.state || TERMINAL.has(job.state)) {
					void qc.invalidateQueries({ queryKey: keys.nodes });
					void qc.invalidateQueries({ queryKey: keys.nodeUpdatePolicy });
					void qc.invalidateQueries({ queryKey: ['audit'] });
				}
				qc.setQueryData<Job>(keys.job(job.id), job);
			}
			if (job.machine_id) {
				// A create job that finished frees the image it cloned (its "used by" count).
				if (job.kind === 'create_machine' || job.kind === 'delete_machine') {
					if (TERMINAL.has(job.state)) void qc.invalidateQueries({ queryKey: keys.images });
				}
				const mid = job.machine_id;
				patchMachineJobPages(qc, mid, job);
				if (TERMINAL.has(job.state)) {
					if (SNAPSHOT_JOBS.has(job.kind))
						void qc.invalidateQueries({ queryKey: keys.snapshots(mid) });
					if (PACK_JOB_KINDS.has(job.kind)) {
						void qc.invalidateQueries({ queryKey: keys.machinePacks(mid) });
						void qc.invalidateQueries({ queryKey: keys.machine(mid) });
						void qc.invalidateQueries({ queryKey: keys.machines });
					}
					if (job.kind === 'resize_machine') {
						void qc.invalidateQueries({ queryKey: keys.machine(mid) });
						void qc.invalidateQueries({ queryKey: keys.machines });
					}
					if (job.kind === 'update_media') {
						void qc.invalidateQueries({ queryKey: keys.machine(mid) });
						void qc.invalidateQueries({ queryKey: keys.machineMedia(mid) });
						void qc.invalidateQueries({ queryKey: keys.machines });
						void qc.invalidateQueries({ queryKey: keys.images });
					}
					void qc.invalidateQueries({ queryKey: ['audit'] });
				}
			}
			break;
		}
		case 'node': {
			const n = ev.data;
			const prev = qc.getQueryData<NodeInfo[]>(keys.nodes)?.find((x) => x.id === n.id);
			qc.setQueryData<NodeInfo[]>(keys.nodes, (list) => upsertById(list, n));
			qc.setQueryData<HostCapacity>(keys.capacity, (cap) =>
				cap ? { ...cap, nodes: upsertById(cap.nodes, n) ?? cap.nodes } : cap
			);
			void qc.invalidateQueries({ queryKey: keys.capacity });
			if (prev?.update_state !== n.update_state) {
				void qc.invalidateQueries({ queryKey: keys.nodeUpdatePolicy });
			}
			break;
		}
		case 'node_rollout': {
			const rollout = ev.data;
			qc.setQueryData<NodeUpdateOverview>(keys.nodeUpdatePolicy, (prev) =>
				prev ? { ...prev, rollout } : prev
			);
			if (rollout.state === 'completed' || rollout.state === 'cancelled') {
				void qc.invalidateQueries({ queryKey: keys.nodeUpdatePolicy });
				void qc.invalidateQueries({ queryKey: keys.nodes });
				void qc.invalidateQueries({ queryKey: ['audit'] });
			}
			break;
		}
		case 'resync': {
			void qc.invalidateQueries();
			sinks.resync?.();
			break;
		}
	}
}

/** Parse one SSE `data:` payload; null for anything that isn't a known event. */
export function parseEvent(data: string): Event | null {
	try {
		const ev: unknown = JSON.parse(data);
		if (
			ev &&
			typeof ev === 'object' &&
			'type' in ev &&
			typeof ev.type === 'string' &&
			['job', 'machine', 'machine_deleted', 'node', 'node_rollout', 'resync'].includes(ev.type)
		)
			return ev as Event;
	} catch {
		// ignore keep-alives and junk
	}
	return null;
}
