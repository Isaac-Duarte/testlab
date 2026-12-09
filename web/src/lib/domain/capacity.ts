// What a machine would cost: host RAM (shared by the team) and the user's quota.
//
// Host RAM follows labd's admission control (`admit_memory`): free for machines =
// MemAvailable - reserved - RAM promised to machines still being created or started.
// Quotas follow ADR-0002 #1: CPU and RAM count running machines only, disk counts every
// machine except archived ones (they live in the archive, not on the host), and admins are
// exempt (admission control still applies to them).
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { User } from '#lib/api/types/User.js';
import { ACTIVE_STATES } from './status.js';
import { gb } from './format.js';

export interface HostRam {
	totalMib: number;
	/** Held back for other services on the host. */
	reservedMib: number;
	/** What machines may use in total: total - reserved. */
	poolMib: number;
	/** Free for a new or starting machine right now. */
	freeMib: number;
	/** pool - free. */
	usedMib: number;
}

/** RAM promised to machines that are creating or starting (not yet visible in MemAvailable). */
export function pendingMib(machines: Machine[]): number {
	return machines
		.filter((m) => m.state === 'creating' || m.state === 'starting')
		.reduce((n, m) => n + m.resources.memory_mib, 0);
}

export function hostRam(cap: HostCapacity, pending = 0): HostRam {
	const poolMib = Math.max(0, cap.memory_total_mib - cap.memory_reserved_mib);
	const freeMib = Math.min(
		poolMib,
		Math.max(0, cap.memory_available_mib - cap.memory_reserved_mib - pending)
	);
	return {
		totalMib: cap.memory_total_mib,
		reservedMib: cap.memory_reserved_mib,
		poolMib,
		freeMib,
		usedMib: poolMib - freeMib
	};
}

export interface QuotaUse {
	/** vCPUs of running machines. */
	vcpus: number;
	/** RAM of running machines. */
	memoryMib: number;
	/** Disk of every machine that isn't archived. */
	diskGib: number;
	/** Machines that are running (or creating/starting/paused). */
	running: number;
}

export function isActive(m: Pick<Machine, 'state'>): boolean {
	return ACTIVE_STATES.includes(m.state);
}

export function quotaUse(owned: Machine[]): QuotaUse {
	const use: QuotaUse = { vcpus: 0, memoryMib: 0, diskGib: 0, running: 0 };
	for (const m of owned) {
		// Archived machines live in the archive, not on the host's disk (labd's check_disk_quota).
		if (m.state !== 'archived') use.diskGib += m.resources.disk_gib;
		if (isActive(m)) {
			use.vcpus += m.resources.vcpus;
			use.memoryMib += m.resources.memory_mib;
			use.running += 1;
		}
	}
	return use;
}

export type ProblemKind = 'host-ram' | 'quota-ram' | 'quota-cpu' | 'quota-disk' | 'quota-running';

export interface Problem {
	kind: ProblemKind;
	/** What's wrong and what to do, as sentences. */
	message: string;
}

export interface Cost {
	resources: Resources;
	host: {
		/** Unknown while capacity is loading or failed to load. */
		known: boolean;
		usedMib: number;
		addMib: number;
		poolMib: number;
		freeMib: number;
		freeAfterMib: number;
		fits: boolean;
	};
	quota: {
		exempt: boolean;
		use: QuotaUse;
		after: QuotaUse;
		max: User['quota'];
		fits: boolean;
	};
	fits: boolean;
	/** Host problems first, then quota problems. Empty when it fits. */
	problems: Problem[];
	/** Short tag for a preset card: "Won’t fit", "Over your quota" or "". */
	tag: string;
	/** One line under a preset: what it uses, or why it doesn't fit. */
	line: string;
}

export interface CostContext {
	cap: HostCapacity | null | undefined;
	me: User;
	/** The user's own machines. */
	owned: Machine[];
	/** RAM promised to creating/starting machines (see `pendingMib`). */
	pending?: number;
}

/**
 * The cost of creating (and so starting) a machine of size `res`. Creating counts against
 * `max_running` too, because a new machine starts right away. `count` > 1: that many at
 * once (WP-15), all checked together like labd does.
 */
export function sizeCost(one: Resources, ctx: CostContext, count = 1): Cost {
	const problems: Problem[] = [];
	const res: Resources =
		count === 1
			? one
			: {
					vcpus: one.vcpus * count,
					memory_mib: one.memory_mib * count,
					disk_gib: one.disk_gib * count
				};
	const addMib = res.memory_mib;

	const ram = ctx.cap ? hostRam(ctx.cap, ctx.pending ?? 0) : null;
	const hostFits = ram ? addMib <= ram.freeMib : true;
	if (ram && !hostFits) {
		problems.push({
			kind: 'host-ram',
			message: `Needs ${gb(addMib)}, but only ${gb(ram.freeMib)} is free on the host. Stop a machine to free RAM.`
		});
	}

	const exempt = ctx.me.role === 'admin';
	const use = quotaUse(ctx.owned);
	const max = ctx.me.quota;
	const after: QuotaUse = {
		vcpus: use.vcpus + res.vcpus,
		memoryMib: use.memoryMib + res.memory_mib,
		diskGib: use.diskGib + res.disk_gib,
		running: use.running + count
	};
	if (!exempt) {
		if (after.memoryMib > max.max_memory_mib)
			problems.push({
				kind: 'quota-ram',
				message: `Your running machines would use ${gb(after.memoryMib)} of your ${gb(max.max_memory_mib)} quota. Stop one first, or ask an admin for more.`
			});
		if (after.vcpus > max.max_vcpus)
			problems.push({
				kind: 'quota-cpu',
				message: `Your running machines would use ${after.vcpus} of your ${max.max_vcpus} vCPU quota. Stop one, pick a smaller size, or ask an admin for more.`
			});
		if (after.diskGib > max.max_disk_gib)
			problems.push({
				kind: 'quota-disk',
				message: `Your machines would use ${after.diskGib} GB of your ${max.max_disk_gib} GB disk quota. Delete or archive a machine, or ask an admin for more.`
			});
		if (use.running + count > max.max_running)
			problems.push({
				kind: 'quota-running',
				message:
					count === 1
						? `You have ${use.running} running ${use.running === 1 ? 'machine' : 'machines'} (limit ${max.max_running}). Stop one first, or ask an admin to raise the limit.`
						: `You have ${use.running} running ${use.running === 1 ? 'machine' : 'machines'}, and ${count} more would pass your limit of ${max.max_running}. Stop some first, or ask an admin to raise the limit.`
			});
	}
	const quotaFits = !problems.some((p) => p.kind.startsWith('quota'));
	const fits = hostFits && quotaFits;
	const tag = !hostFits ? 'Won’t fit' : !quotaFits ? 'Over your quota' : '';
	const line =
		problems[0]?.message ??
		(ram
			? `Uses ${gb(addMib)} of ${gb(ram.freeMib)} free on the host`
			: `Uses ${gb(addMib)} of RAM.`);

	return {
		resources: res,
		host: {
			known: !!ram,
			usedMib: ram?.usedMib ?? 0,
			addMib,
			poolMib: ram?.poolMib ?? 0,
			freeMib: ram?.freeMib ?? 0,
			freeAfterMib: ram ? Math.max(0, ram.freeMib - addMib) : 0,
			fits: hostFits
		},
		quota: { exempt, use, after, max, fits: quotaFits },
		fits,
		problems,
		tag,
		line
	};
}

/** How many of `count` machines of size `one` fit (host RAM and quota), from `count` down to 0. */
export function howManyFit(one: Resources, ctx: CostContext, count: number): number {
	for (let k = count; k > 0; k--) if (sizeCost(one, ctx, k).fits) return k;
	return 0;
}

/** Meter colour by fill: grey/primary normally, amber from 80%, red from 95% (Components page). */
export function meterLevel(used: number, total: number): 'ok' | 'warn' | 'err' {
	if (total <= 0) return 'ok';
	const f = used / total;
	return f >= 0.95 ? 'err' : f >= 0.8 ? 'warn' : 'ok';
}

/** Percent of `total` (0..100), safe for 0. */
export function pct(part: number, total: number): number {
	if (total <= 0) return 0;
	return Math.max(0, Math.min(100, (part / total) * 100));
}
