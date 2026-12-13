// Pure helpers for ADR-0008 Generic Software Packs, Profiles, Runbooks, Health Badges,
// Snapshots (`before-<pack_slug>`), and RevertDialog reinstall diffing.
import type { HealthCheckStatus } from '#lib/api/types/HealthCheckStatus.js';
import type { HealthState } from '#lib/api/types/HealthState.js';
import type { JobKind } from '#lib/api/types/JobKind.js';
import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
import type { MachinePackSummary } from '#lib/api/types/MachinePackSummary.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { PackManifest } from '#lib/api/types/PackManifest.js';
import type { PackMode } from '#lib/api/types/PackMode.js';
import type { PackProfile } from '#lib/api/types/PackProfile.js';
import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
import type { RunbookManifest } from '#lib/api/types/RunbookManifest.js';
import type { Snapshot } from '#lib/api/types/Snapshot.js';
import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
import type { StatusLook } from './status.js';

export const PACK_OSES: readonly { os: OsFamily; label: string }[] = [
	{ os: 'windows', label: 'Windows' },
	{ os: 'linux', label: 'Linux' },
	{ os: 'mac_os', label: 'macOS' }
];

export const PACK_JOB_KINDS: ReadonlySet<JobKind> = new Set<JobKind>([
	'install_pack',
	'uninstall_pack',
	'check_pack_health',
	'collect_pack_logs',
	'run_pack_action',
	'run_runbook',
	'create_machine',
	'revert'
]);

export function packModeLabel(mode: PackMode): string {
	switch (mode) {
		case 'automatic':
			return 'Automatic';
		case 'guided':
			return 'Guided checklist';
		case 'off':
			return 'Off';
	}
}

export interface PackHealthLook extends StatusLook {
	deferred: boolean;
}

/** Status badge for one pack on a machine (§9.4). */
export function packHealthLook(
	pack: Pick<MachinePackSummary, 'state' | 'healthy' | 'deferred_start'>
): PackHealthLook {
	switch (pack.state) {
		case 'installing':
			return { tone: 'busy', shape: 'ring', label: 'Installing', deferred: false };
		case 'failed':
			return { tone: 'err', shape: 'triangle', label: 'Failed', deferred: false };
		case 'degraded':
			return { tone: 'busy', shape: 'triangle', label: 'Degraded', deferred: false };
		case 'not_installed':
			return { tone: 'stop', shape: 'square', label: 'Not installed', deferred: false };
		case 'installed':
			if (pack.healthy) {
				return { tone: 'run', shape: 'circle', label: 'Healthy', deferred: false };
			}
			if (pack.deferred_start) {
				return {
					tone: 'pause',
					shape: 'circle',
					label: 'Installed · starts on next boot',
					deferred: true
				};
			}
			return { tone: 'err', shape: 'triangle', label: 'Unhealthy', deferred: false };
	}
}

export function healthCheckItemLook(status: HealthCheckStatus): StatusLook {
	switch (status) {
		case 'ok':
			return { tone: 'run', shape: 'circle', label: 'OK' };
		case 'warn':
			return { tone: 'busy', shape: 'triangle', label: 'Warning' };
		case 'error':
			return { tone: 'err', shape: 'triangle', label: 'Error' };
		case 'info':
			return { tone: 'stop', shape: 'square', label: 'Info' };
	}
}

export interface ProgressivePackBadge {
	mode: 'none' | 'single' | 'aggregate';
	count: number;
	label: string;
	tone: StatusLook['tone'];
	shape: StatusLook['shape'];
	title: string;
}

/**
 * Progressive disclosure badge for `MachineCard` (§9.1):
 * - 0 active packs → `none`
 * - 1 active pack → clean single status badge (`<pack>: Healthy` / `Installed · starts on next boot` / …)
 * - 2+ active packs → compact aggregate pill (`2 packs · Healthy` / `2 packs · 1 unhealthy`)
 */
export function summarizeMachinePacks(packs: MachinePackSummary[]): ProgressivePackBadge {
	const active = packs.filter((p) => p.state !== 'not_installed');
	if (active.length === 0) {
		return {
			mode: 'none',
			count: 0,
			label: 'No software',
			tone: 'stop',
			shape: 'square',
			title: 'No software packs installed'
		};
	}
	if (active.length === 1) {
		const only = active[0]!;
		const look = packHealthLook(only);
		return {
			mode: 'single',
			count: 1,
			label: `${only.pack_name} · ${look.label}`,
			tone: look.tone,
			shape: look.shape,
			title: only.summary ?? `${only.pack_name}: ${look.label}`
		};
	}

	let installing = 0;
	let failed = 0;
	let unhealthy = 0;
	let degraded = 0;
	let deferred = 0;
	for (const p of active) {
		if (p.state === 'installing') installing++;
		else if (p.state === 'failed') failed++;
		else if (p.state === 'degraded') degraded++;
		else if (p.state === 'installed' && !p.healthy) {
			if (p.deferred_start) deferred++;
			else unhealthy++;
		}
	}

	const count = active.length;
	const detailTitle = active.map((p) => `${p.pack_name}: ${packHealthLook(p).label}`).join('\n');

	if (failed > 0 || unhealthy > 0) {
		const bad = failed + unhealthy;
		return {
			mode: 'aggregate',
			count,
			label: `${count} packs · ${bad} unhealthy`,
			tone: 'err',
			shape: 'triangle',
			title: detailTitle
		};
	}
	if (installing > 0) {
		return {
			mode: 'aggregate',
			count,
			label: `${count} packs · ${installing} installing`,
			tone: 'busy',
			shape: 'ring',
			title: detailTitle
		};
	}
	if (degraded > 0) {
		return {
			mode: 'aggregate',
			count,
			label: `${count} packs · ${degraded} degraded`,
			tone: 'busy',
			shape: 'triangle',
			title: detailTitle
		};
	}
	if (deferred > 0) {
		return {
			mode: 'aggregate',
			count,
			label: `${count} packs · ${deferred} pending boot`,
			tone: 'pause',
			shape: 'circle',
			title: detailTitle
		};
	}
	return {
		mode: 'aggregate',
		count,
		label: `${count} packs · Healthy`,
		tone: 'run',
		shape: 'circle',
		title: detailTitle
	};
}

/** Find automatic pre-install snapshots (`before-<pack_slug>`) for quick-revert callouts. */
export function beforePackSnapshots(snapshots: Snapshot[]): { snapshot: Snapshot; slug: string }[] {
	const out: { snapshot: Snapshot; slug: string }[] = [];
	for (const snapshot of snapshots) {
		const match = /^before-([a-z0-9][a-z0-9-]*)$/.exec(snapshot.name);
		if (
			match?.[1] &&
			snapshot.name !== 'before-reset' &&
			!snapshot.name.startsWith('before-reset-') &&
			snapshot.name !== 'before-change' &&
			snapshot.name !== 'before-base-image' &&
			!snapshot.name.startsWith('before-run-')
		) {
			out.push({ snapshot, slug: match[1] });
		}
	}
	return out;
}

/**
 * Determine which currently installed packs will be removed when reverting to `snapshot`,
 * using `snapshot.clean_packs` (or `snapshot.packs_snapshot`).
 */
export function removedPacksOnRevert(
	currentPacks: MachinePackSummary[],
	snapshot: Pick<Snapshot, 'name' | 'clean_packs' | 'packs_snapshot'>
): MachinePackSummary[] {
	const installed = currentPacks.filter((p) => p.state === 'installed' || p.state === 'degraded');
	if (installed.length === 0) return [];
	const presentIds = new Set<string>();
	if (snapshot.clean_packs && snapshot.clean_packs.length > 0) {
		for (const id of snapshot.clean_packs) presentIds.add(id);
	} else if (snapshot.packs_snapshot && snapshot.packs_snapshot.length > 0) {
		for (const ps of snapshot.packs_snapshot) {
			if (ps.state === 'installed' || ps.state === 'degraded') presentIds.add(ps.pack_id);
		}
	}
	// Only show removal diff when reverting to `clean` or when the snapshot explicitly recorded packs_snapshot/clean_packs
	if (
		snapshot.name !== 'clean' &&
		snapshot.clean_packs === undefined &&
		snapshot.packs_snapshot === undefined
	) {
		return [];
	}
	return installed.filter((p) => !presentIds.has(p.pack_id));
}

/** Packs available for a given OS family, alongside any matching profiles. */
export function packsForOs(
	packs: SoftwarePackSummary[] | undefined,
	os: OsFamily
): SoftwarePackSummary[] {
	return (packs ?? []).filter((p) => p.supported_os.includes(os));
}

/** Profiles belonging to a specific pack. */
export function profilesForPack(
	profiles: PackProfile[] | undefined,
	packId: string
): PackProfile[] {
	return (profiles ?? []).filter((p) => p.pack_id === packId);
}

/** Pick default profile ID when a pack has exactly one profile (auto-select sole profile). */
export function defaultProfileIdForPack(
	pack: Pick<SoftwarePackSummary, 'id' | 'requires_profile'>,
	profiles: PackProfile[]
): string | undefined {
	const matching = profiles.filter((p) => p.pack_id === pack.id);
	if (matching.length === 1) return matching[0]!.id;
	if (pack.requires_profile && matching.length > 0) return matching[0]!.id;
	return undefined;
}

/** Format a human-readable list of active packs on a machine detail. */
export function activeMachinePacks(packs: MachinePackDetail[]): MachinePackDetail[] {
	return packs.filter((p) => p.state !== 'not_installed');
}

export function isPackInstalledState(state: HealthState): boolean {
	return state === 'installed' || state === 'degraded';
}

/** Starter PackManifest for creating a new pack in the Admin → Software visual editor. */
export function emptyPackManifest(): PackManifest {
	return {
		schema_version: 1,
		slug: '',
		name: '',
		version: '1.0.0',
		category: 'general',
		description: '',
		health: { on_revert: true, on_boot: false },
		params: [],
		install_options: [],
		os: {
			windows: { mode: 'off', shell: 'powershell' },
			linux: { mode: 'off', shell: 'bash' },
			mac_os: { mode: 'off', shell: 'bash' }
		},
		actions: [],
		required_node_labels: []
	};
}

export type ResourceScopeFilter = 'all' | 'global' | 'mine' | 'shared';

/** Filter a global/user software resource against the All / Global / Mine / Shared with me tabs. */
export function matchesResourceScopeFilter(
	item: { scope: ResourceScope; owner_id?: string },
	filter: ResourceScopeFilter,
	myUserId: string
): boolean {
	switch (filter) {
		case 'all':
			return true;
		case 'global':
			return item.scope === 'global';
		case 'mine':
			return item.scope === 'user' && item.owner_id === myUserId;
		case 'shared':
			return item.scope === 'user' && item.owner_id !== myUserId;
	}
}

/** Deduplicated, sorted node placement labels reported across compute nodes. */
export function availableNodeLabels(
	nodes: readonly { labels?: readonly string[] }[] | undefined
): string[] {
	const seen = new Set<string>();
	for (const node of nodes ?? []) {
		for (const raw of node.labels ?? []) {
			const trimmed = raw.trim();
			if (trimmed) seen.add(trimmed);
		}
	}
	return [...seen].sort((a, b) => a.localeCompare(b));
}

/** Starter RunbookManifest for creating a new runbook in the Admin → Software editor. */
export function emptyRunbookManifest(): RunbookManifest {
	return {
		schema_version: 1,
		slug: '',
		name: '',
		version: '1.0.0',
		category: 'diagnostics',
		description: '',
		safety_snapshot: false,
		confirm: false,
		collect_bundle: false,
		params: [],
		os: {}
	};
}
