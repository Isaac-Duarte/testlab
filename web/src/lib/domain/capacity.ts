// What a machine would cost: host RAM (shared by the team) and the user's quota.
//
// Host RAM follows labd's admission control (`admit_memory`): free for machines =
// MemAvailable - reserved - RAM promised to machines still being created or started.
// Quotas: CPU and RAM count running machines only, disk counts every machine except
// archived ones (they live in the archive, not on the host), and admins are exempt
// (admission control still applies to them).
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NodeCapacity } from '#lib/api/types/NodeCapacity.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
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

function ramFrom(
	totalMib: number,
	availableMib: number,
	reservedMib: number,
	pending = 0
): HostRam {
	const poolMib = Math.max(0, totalMib - reservedMib);
	const freeMib = Math.min(poolMib, Math.max(0, availableMib - reservedMib - pending));
	return {
		totalMib,
		reservedMib,
		poolMib,
		freeMib,
		usedMib: poolMib - freeMib
	};
}

/** RAM promised to machines that are creating or starting (not yet visible in MemAvailable). */
export function pendingMib(machines: Machine[]): number {
	return machines
		.filter((m) => m.state === 'creating' || m.state === 'starting')
		.reduce((n, m) => n + m.resources.memory_mib, 0);
}

/** RAM promised to creating/starting machines on one provider (keeps Linux and Tart pools separate). */
export function pendingMibFor(machines: Machine[], provider: ProviderKind): number {
	return machines
		.filter((m) => m.provider === provider && (m.state === 'creating' || m.state === 'starting'))
		.reduce((n, m) => n + m.resources.memory_mib, 0);
}

/** RAM promised to creating/starting machines scheduled on a specific compute node. */
export function pendingMibForNode(machines: readonly Machine[], nodeId: string): number {
	return machines
		.filter((m) => m.node_id === nodeId && (m.state === 'creating' || m.state === 'starting'))
		.reduce((n, m) => n + m.resources.memory_mib, 0);
}

/** Count of active (running/creating/starting/paused) machines on a specific provider. */
export function activeProviderCount(machines: Machine[], provider: ProviderKind): number {
	return machines.filter((m) => m.provider === provider && isActive(m)).length;
}

export function hostRam(cap: HostCapacity, pending = 0): HostRam {
	return ramFrom(cap.memory_total_mib, cap.memory_available_mib, cap.memory_reserved_mib, pending);
}

/** Usable RAM pool on a remote compute node (e.g. an Apple Silicon Mac Tart node). */
export function nodeRam(cap: NodeCapacity, pending = 0): HostRam {
	return ramFrom(cap.memory_total_mib, cap.memory_available_mib, cap.memory_reserved_mib, pending);
}

export interface RamDisplay {
	/** Formatted total RAM, e.g. `"63 GB"`. */
	total: string;
	/** Formatted reserved RAM, e.g. `"8 GB"`. */
	reserved: string;
	/** Formatted machine-usable pool (`total - reserved`), e.g. `"55 GB"`. */
	pool: string;
	/** Formatted used RAM (`pool - free`), e.g. `"25 GB"`. */
	used: string;
	/** Used amount without unit when it shares `pool`'s unit, e.g. `"25"` for `"25 of 55 GB"`. */
	usedShort: string;
	/** Formatted free RAM, e.g. `"30 GB"`. */
	free: string;
}

function fmtTenthsGb(tenths: number): string {
	return tenths % 10 === 0 ? `${tenths / 10}` : (tenths / 10).toFixed(1);
}

/**
 * Format a `HostRam` breakdown so displayed numbers always reconcile (`used + free === pool` and
 * `pool + reserved === total`), preventing off-by-1 GB rounding drift when values are rounded
 * independently.
 */
export function formatRamDisplay(ram: HostRam): RamDisplay {
	if (ram.poolMib >= 10 * 1024) {
		const totalGb = Math.round(ram.totalMib / 1024);
		const reservedGb = Math.min(totalGb, Math.round(ram.reservedMib / 1024));
		const poolGb = Math.max(0, totalGb - reservedGb);
		if (ram.freeMib > 0 && ram.freeMib < 1024) {
			const freeMb = Math.round(ram.freeMib);
			const usedTenths = Math.max(0, Math.round(((poolGb * 1024 - freeMb) / 1024) * 10));
			const usedNum = fmtTenthsGb(usedTenths);
			return {
				total: `${totalGb} GB`,
				reserved: `${reservedGb} GB`,
				pool: `${poolGb} GB`,
				used: `${usedNum} GB`,
				usedShort: usedNum,
				free: `${freeMb} MB`
			};
		}
		const freeGb = Math.min(poolGb, Math.round(ram.freeMib / 1024));
		const usedGb = Math.max(0, poolGb - freeGb);
		return {
			total: `${totalGb} GB`,
			reserved: `${reservedGb} GB`,
			pool: `${poolGb} GB`,
			used: `${usedGb} GB`,
			usedShort: `${usedGb}`,
			free: `${freeGb} GB`
		};
	}

	if (ram.poolMib >= 1024) {
		const totalTenths = Math.round((ram.totalMib / 1024) * 10);
		const reservedTenths = Math.min(totalTenths, Math.round((ram.reservedMib / 1024) * 10));
		const poolTenths = Math.max(0, totalTenths - reservedTenths);
		const freeTenths = Math.min(poolTenths, Math.round((ram.freeMib / 1024) * 10));
		const usedTenths = Math.max(0, poolTenths - freeTenths);
		const usedNum = fmtTenthsGb(usedTenths);
		return {
			total: `${fmtTenthsGb(totalTenths)} GB`,
			reserved: `${fmtTenthsGb(reservedTenths)} GB`,
			pool: `${fmtTenthsGb(poolTenths)} GB`,
			used: `${usedNum} GB`,
			usedShort: usedNum,
			free: `${fmtTenthsGb(freeTenths)} GB`
		};
	}

	const totalMb = Math.round(ram.totalMib);
	const reservedMb = Math.min(totalMb, Math.round(ram.reservedMib));
	const poolMb = Math.max(0, totalMb - reservedMb);
	const freeMb = Math.min(poolMb, Math.round(ram.freeMib));
	const usedMb = Math.max(0, poolMb - freeMb);
	return {
		total: gb(ram.totalMib),
		reserved: gb(ram.reservedMib),
		pool: `${poolMb} MB`,
		used: `${usedMb} MB`,
		usedShort: `${usedMb}`,
		free: `${freeMb} MB`
	};
}

/** First configured Tart remote node in `HostCapacity`, if any. */
export function tartNode(cap: HostCapacity | null | undefined): NodeInfo | undefined {
	return cap?.nodes?.find((n) => n.provider === 'tart');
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

export type ProblemKind =
	| 'host-ram'
	| 'node-offline'
	| 'node-slots'
	| 'quota-ram'
	| 'quota-cpu'
	| 'quota-disk'
	| 'quota-running';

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
	/** RAM promised to creating/starting machines on the target host/node (`pendingMibFor`). */
	pending?: number;
	/**
	 * When sizing a machine on a remote compute node (e.g. macOS on a Tart node or a selected/best-fit KVM node),
	 * pass the node record here (`null` if none is online/eligible). Omit for fallback aggregate sizing.
	 */
	node?: NodeInfo | null;
	/** Active machines already tracked on `node` (combined with `node.capacity.running_vms`). */
	nodeActive?: number;
	/** OS family being sized (improves no-node messaging when `node === null`). */
	os?: OsFamily;
	/** Placement labels required by the machine, image, or selected packs. */
	requiredLabels?: readonly string[];
}

interface TargetFit {
	ram: HostRam | null;
	fits: boolean;
	targetLabel: string;
	offline: boolean;
}

function evaluateTarget(
	ctx: CostContext,
	addMib: number,
	count: number,
	problems: Problem[]
): TargetFit {
	if (ctx.node === undefined) {
		const ram = ctx.cap ? hostRam(ctx.cap, ctx.pending ?? 0) : null;
		const fits = ram ? addMib <= ram.freeMib : true;
		if (ram && !fits) {
			problems.push({
				kind: 'host-ram',
				message: `Needs ${gb(addMib)}, but only ${gb(ram.freeMib)} is free on the host. Stop a machine to free RAM.`
			});
		}
		return { ram, fits, targetLabel: 'the host', offline: false };
	}

	const node = ctx.node;
	if (!node || node.status !== 'online') {
		const missingMessage = node
			? node.provider === 'tart'
				? `${node.name} is offline. Reconnect the Mac node to create or start macOS machines.`
				: `${node.name} is offline. Reconnect this node or pick another node.`
			: ctx.os && ctx.os !== 'mac_os'
				? ctx.requiredLabels?.length
					? `No online node matches labels: ${ctx.requiredLabels.join(', ')}.`
					: 'No eligible compute node is online right now.'
				: 'No Mac node is connected. Connect a Tart Mac node to run macOS machines.';
		problems.push({
			kind: 'node-offline',
			message: missingMessage
		});
		return {
			ram: null,
			fits: false,
			targetLabel:
				node?.name ?? (ctx.os && ctx.os !== 'mac_os' ? 'eligible nodes' : 'the Mac node'),
			offline: true
		};
	}

	const ncap = node.capacity;
	if (!ncap) {
		return { ram: null, fits: true, targetLabel: node.name, offline: false };
	}

	const isTart = node.provider === 'tart';
	const vmKind = isTart ? 'macOS ' : '';
	const maxVmsLimit = ncap.max_vms > 0 ? ncap.max_vms : null;

	const ram = nodeRam(ncap, ctx.pending ?? 0);
	const running = Math.max(ncap.running_vms, ctx.nodeActive ?? 0);
	let slotsFit = true;
	if (maxVmsLimit !== null) {
		const slotsFree = Math.max(0, maxVmsLimit - running);
		slotsFit = count <= slotsFree;
		if (!slotsFit) {
			problems.push({
				kind: 'node-slots',
				message:
					slotsFree === 0
						? `${node.name} already has ${running} of ${maxVmsLimit} ${vmKind}${maxVmsLimit === 1 ? 'VM' : 'VMs'} running. Stop one first.`
						: `${node.name} only has room for ${slotsFree} more ${vmKind}${slotsFree === 1 ? 'VM' : 'VMs'} (${running} of ${maxVmsLimit} running).`
			});
		}
	}

	const ramFits = addMib <= ram.freeMib;
	if (!ramFits) {
		problems.push({
			kind: 'host-ram',
			message: isTart
				? `Needs ${gb(addMib)}, but only ${gb(ram.freeMib)} is free on ${node.name}. Stop a macOS machine or free RAM on the Mac.`
				: `Needs ${gb(addMib)}, but only ${gb(ram.freeMib)} is free on ${node.name}. Stop a machine to free RAM.`
		});
	}

	return { ram, fits: slotsFit && ramFits, targetLabel: node.name, offline: false };
}

/**
 * The cost of creating (and so starting) a machine of size `res`. Creating counts against
 * `max_running` too, because a new machine starts right away. `count` > 1: that many at
 * once, all checked together like labd does.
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

	const target = evaluateTarget(ctx, addMib, count, problems);
	const { ram, fits: hostFits } = target;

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
	const tag = target.offline
		? 'Offline'
		: !hostFits
			? 'Won’t fit'
			: !quotaFits
				? 'Over your quota'
				: '';
	const line =
		problems[0]?.message ??
		(ram
			? `Uses ${gb(addMib)} of ${gb(ram.freeMib)} free on ${target.targetLabel}`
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

/** Map a meter fill ratio straight to a Meter segment kind ('used', 'warn', or 'err'). */
export function meterKind(used: number, total: number): 'used' | 'warn' | 'err' {
	const lvl = meterLevel(used, total);
	return lvl === 'ok' ? 'used' : lvl;
}

/** Percent of `total` (0..100), safe for 0. */
export function pct(part: number, total: number): number {
	if (total <= 0) return 0;
	return Math.max(0, Math.min(100, (part / total) * 100));
}
