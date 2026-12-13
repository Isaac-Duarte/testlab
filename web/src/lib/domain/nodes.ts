// Pure helpers for multi-node fleet management, version skew badges, capabilities, and placement.
import type { ComponentStatus } from '#lib/api/types/ComponentStatus.js';
import type { DoctorCheckStatus } from '#lib/api/types/DoctorCheckStatus.js';
import type { Image } from '#lib/api/types/Image.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NodeCapabilities } from '#lib/api/types/NodeCapabilities.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { NodeJoinTokenInfo } from '#lib/api/types/NodeJoinTokenInfo.js';
import type { NodeRolloutState } from '#lib/api/types/NodeRolloutState.js';
import type { NodeUpdateDrainMode } from '#lib/api/types/NodeUpdateDrainMode.js';
import type { NodeUpdateOverride } from '#lib/api/types/NodeUpdateOverride.js';
import type { NodeUpdatePolicyMode } from '#lib/api/types/NodeUpdatePolicyMode.js';
import type { NodeUpdateState } from '#lib/api/types/NodeUpdateState.js';
import type { NodeVersionStatus } from '#lib/api/types/NodeVersionStatus.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { Shape, StatusLook } from './status.js';
import { nodeRam, pendingMibForNode } from './capacity.js';

const ACTIVE_UPDATE_STATES = new Set<NodeUpdateState>([
	'queued',
	'staging',
	'draining',
	'quiescing',
	'applying',
	'restarting',
	'verifying'
]);

const CANCELLABLE_UPDATE_STATES = new Set<NodeUpdateState>([
	'queued',
	'staging',
	'draining',
	'quiescing'
]);

export function isNodeUpdating(state: NodeUpdateState | null | undefined): boolean {
	return !!state && ACTIVE_UPDATE_STATES.has(state);
}

export function isNodeUpdateCancellable(state: NodeUpdateState | null | undefined): boolean {
	return !!state && CANCELLABLE_UPDATE_STATES.has(state);
}

export function nodeStatusLook(
	node: Pick<NodeInfo, 'status' | 'draining'> & Partial<Pick<NodeInfo, 'update_state'>>
): StatusLook {
	if (isNodeUpdating(node.update_state)) {
		return { tone: 'busy', shape: 'ring', label: 'Updating' };
	}
	if (node.status === 'offline') {
		return { tone: 'err', shape: 'square', label: 'Offline' };
	}
	if (node.draining) {
		return { tone: 'busy', shape: 'bars', label: 'Draining' };
	}
	return { tone: 'run', shape: 'circle', label: 'Online' };
}

export function versionStatusLook(status: NodeVersionStatus): {
	tone: 'ok' | 'warn' | 'err';
	label: string;
} {
	switch (status) {
		case 'up_to_date':
			return { tone: 'ok', label: 'Up to date' };
		case 'update_available':
			return { tone: 'warn', label: 'Update available' };
		case 'incompatible':
			return { tone: 'err', label: 'Incompatible' };
	}
}

export function versionStatusShape(status: NodeVersionStatus): Shape {
	switch (status) {
		case 'up_to_date':
			return 'circle';
		case 'update_available':
			return 'triangle';
		case 'incompatible':
			return 'square';
	}
}

/** Format a node's version chip: `v0.3.2 → v0.4.0` when outdated, else `v0.4.0 · Up to date`. */
export function formatVersionChip(
	node: Pick<NodeInfo, 'version' | 'version_status' | 'target_version'>,
	controllerVersion?: string
): string {
	const ver = versionStatusLook(node.version_status);
	const target =
		node.target_version ?? (node.version_status !== 'up_to_date' ? controllerVersion : undefined);
	if (node.version && target && target !== node.version) {
		return `v${node.version} → v${target}`;
	}
	if (node.version) {
		return `v${node.version} · ${ver.label}`;
	}
	return ver.label;
}

export function updateStateLabel(state: NodeUpdateState): string {
	switch (state) {
		case 'queued':
			return 'Queued';
		case 'staging':
			return 'Downloading binary';
		case 'draining':
			return 'Draining workloads';
		case 'quiescing':
			return 'Quiescing connections';
		case 'applying':
			return 'Applying update';
		case 'restarting':
			return 'Restarting worker';
		case 'verifying':
			return 'Verifying health';
		case 'succeeded':
			return 'Succeeded';
		case 'rolled_back':
			return 'Rolled back';
		case 'failed':
			return 'Failed';
		case 'cancelled':
			return 'Cancelled';
	}
}

export function updateStateLook(state: NodeUpdateState): StatusLook {
	switch (state) {
		case 'queued':
		case 'staging':
		case 'draining':
		case 'quiescing':
		case 'applying':
		case 'restarting':
		case 'verifying':
			return { tone: 'busy', shape: 'ring', label: updateStateLabel(state) };
		case 'succeeded':
			return { tone: 'run', shape: 'circle', label: 'Succeeded' };
		case 'rolled_back':
			return { tone: 'err', shape: 'triangle', label: 'Rolled back' };
		case 'failed':
			return { tone: 'err', shape: 'triangle', label: 'Failed' };
		case 'cancelled':
			return { tone: 'stop', shape: 'square', label: 'Cancelled' };
	}
}

export function rolloutStateLook(state: NodeRolloutState): StatusLook {
	switch (state) {
		case 'running':
			return { tone: 'busy', shape: 'ring', label: 'Rolling out' };
		case 'paused':
			return { tone: 'err', shape: 'bars', label: 'Paused' };
		case 'completed':
			return { tone: 'run', shape: 'circle', label: 'Completed' };
		case 'cancelled':
			return { tone: 'stop', shape: 'square', label: 'Cancelled' };
	}
}

export function drainModeLabel(mode: NodeUpdateDrainMode): string {
	switch (mode) {
		case 'auto':
			return 'Automatic';
		case 'quiesce':
			return 'Quiesce connections';
		case 'wait_idle':
			return 'Wait until idle';
		case 'hibernate_vms':
			return 'Hibernate VMs';
		case 'stop_vms':
			return 'Stop VMs';
	}
}

export function updatePolicyLabel(policy: NodeUpdateOverride | NodeUpdatePolicyMode): string {
	switch (policy) {
		case 'inherit':
			return 'Inherit';
		case 'auto':
			return 'Automatic';
		case 'manual':
			return 'Manual';
		case 'pinned':
			return 'Pinned';
	}
}

/** Manual host CLI fallback when a worker does not report `capabilities.remote_update`. */
export function manualUpgradeCommand(
	node: Pick<NodeInfo, 'provider' | 'target_version'>,
	controllerVersion?: string
): string {
	const target = node.target_version ?? controllerVersion;
	const verArg = target ? ` --version ${target}` : '';
	return node.provider === 'libvirt'
		? `sudo lab-node upgrade${verArg}`
		: `lab-node upgrade${verArg}`;
}

export const CAPABILITY_LABELS: readonly [keyof NodeCapabilities, string][] = [
	['live_snapshots', 'Live snapshots'],
	['hibernate', 'Hibernate'],
	['net_offline', 'Offline net'],
	['net_isolated', 'Isolated net'],
	['net_slow_tc', 'Traffic shaping'],
	['flatten_disk', 'Base images'],
	['archive_export', 'Archives'],
	['domain_stats', 'Live stats'],
	['remote_update', 'Remote updates']
];

export function enabledCapabilities(caps: NodeCapabilities): string[] {
	return CAPABILITY_LABELS.filter(([k]) => caps[k]).map(([, label]) => label);
}

/** Copyable zero-restart worker join command (§7.3). */
export function buildJoinCommand(serverOrigin: string, secret: string): string {
	const url = serverOrigin.replace(/\/+$/, '');
	return `lab-node join ${url} --token ${secret}`;
}

export type JoinTokenState = 'active' | 'used' | 'expired';

export function joinTokenState(token: NodeJoinTokenInfo, now = Date.now()): JoinTokenState {
	if (token.used_at) return 'used';
	if (Date.parse(token.expires_at) <= now) return 'expired';
	return 'active';
}

export interface NodeCompatibility {
	node: NodeInfo;
	compatible: boolean;
	reason: string;
}

/** Evaluate every registered node for creating a new machine of `os` (and optional placement labels). */
export function evaluateNodesForOs(
	nodes: NodeInfo[],
	os: OsFamily,
	requiredLabels: readonly string[] = []
): NodeCompatibility[] {
	return nodes.map((node) => {
		if (!node.supported_os.includes(os)) {
			return { node, compatible: false, reason: `Doesn’t run ${osLabelShort(os)}` };
		}
		if (node.status !== 'online') {
			return { node, compatible: false, reason: 'Offline' };
		}
		if (node.draining) {
			return { node, compatible: false, reason: 'Draining' };
		}
		if (!node.schedulable) {
			return { node, compatible: false, reason: 'Unschedulable' };
		}
		if (node.version_status === 'incompatible') {
			return { node, compatible: false, reason: 'Incompatible version' };
		}
		if (requiredLabels.length > 0) {
			const missing = requiredLabels.filter((lbl) => !node.labels.includes(lbl));
			if (missing.length > 0) {
				return {
					node,
					compatible: false,
					reason: `Missing ${missing.length === 1 ? 'label' : 'labels'}: ${missing.join(', ')}`
				};
			}
		}
		const cap = node.capacity;
		if (cap && cap.max_vms > 0 && cap.running_vms >= cap.max_vms) {
			return {
				node,
				compatible: false,
				reason: `All ${cap.max_vms} VM ${cap.max_vms === 1 ? 'slot' : 'slots'} used`
			};
		}
		return { node, compatible: true, reason: '' };
	});
}

/** Pick the compatible online node with the most free RAM for automatic placement previews. */
export function pickBestFitNode(
	options: readonly NodeCompatibility[],
	machines: readonly Machine[] = []
): NodeInfo | undefined {
	const eligible = options.filter((o) => o.compatible).map((o) => o.node);
	if (eligible.length === 0) return undefined;
	return [...eligible].sort((a, b) => {
		const aFree = a.capacity ? nodeRam(a.capacity, pendingMibForNode(machines, a.id)).freeMib : -1;
		const bFree = b.capacity ? nodeRam(b.capacity, pendingMibForNode(machines, b.id)).freeMib : -1;
		if (bFree !== aFree) return bFree - aFree;
		return a.name.localeCompare(b.name);
	})[0];
}

/** Return sorted unique placement labels configured across all registered compute nodes. */
export function allNodeLabels(nodes: readonly NodeInfo[]): string[] {
	const seen = new Set<string>();
	for (const n of nodes) {
		for (const lbl of n.labels) {
			const trimmed = lbl.trim();
			if (trimmed) seen.add(trimmed);
		}
	}
	return [...seen].sort((a, b) => a.localeCompare(b));
}

export function osLabelShort(os: OsFamily): string {
	switch (os) {
		case 'windows':
			return 'Windows';
		case 'linux':
			return 'Linux';
		case 'mac_os':
			return 'macOS';
	}
}

export function isNodeOffline(nodes: NodeInfo[] | undefined, nodeId: string): boolean {
	if (!nodes || !nodeId) return false;
	const found = nodes.find((n) => n.id === nodeId);
	return !!found && found.status !== 'online';
}

/** Parse comma- or whitespace-separated labels into a clean unique array. */
export function parseNodeLabels(raw: string): string[] {
	const seen = new Set<string>();
	const out: string[] = [];
	for (const part of raw.split(/[,\s]+/)) {
		const trimmed = part.trim();
		if (trimmed && !seen.has(trimmed)) {
			seen.add(trimmed);
			out.push(trimmed);
		}
	}
	return out;
}

export interface ResolvedCachedImage {
	raw: string;
	label: string;
	shortHash: string | null;
	known: boolean;
}

const HEX_SHA256 = /^[0-9a-f]{64}$/i;

/** Resolve a node's `cached_images` entry (SHA-256 digest or OCI ref) against the image library. */
export function resolveCachedImageName(
	entry: string,
	images: readonly Image[]
): ResolvedCachedImage {
	const needle = entry.trim().toLowerCase();
	const match = images.find(
		(img) =>
			(img.sha256 && img.sha256.toLowerCase() === needle) ||
			img.id.toLowerCase() === needle ||
			img.catalog_id.toLowerCase() === needle
	);
	if (match) {
		return {
			raw: entry,
			label: match.name,
			shortHash: HEX_SHA256.test(needle) ? needle.slice(0, 12) : null,
			known: true
		};
	}
	if (HEX_SHA256.test(needle)) {
		return {
			raw: entry,
			label: needle.slice(0, 12),
			shortHash: needle.slice(0, 12),
			known: false
		};
	}
	return {
		raw: entry,
		label: entry,
		shortHash: null,
		known: false
	};
}

/** Return online, compatible destination nodes for moving a machine. */
export function eligibleMoveTargets(
	nodes: readonly NodeInfo[],
	m: Pick<Machine, 'node_id' | 'provider' | 'os'>
): NodeInfo[] {
	return nodes.filter(
		(n) =>
			n.id !== m.node_id &&
			n.status === 'online' &&
			!n.draining &&
			n.schedulable &&
			n.provider === m.provider &&
			n.supported_os.includes(m.os) &&
			n.version_status !== 'incompatible'
	);
}

export function componentStatusLook(status: ComponentStatus): StatusLook {
	switch (status) {
		case 'ok':
			return { tone: 'run', shape: 'circle', label: 'Healthy' };
		case 'degraded':
			return { tone: 'busy', shape: 'triangle', label: 'Degraded' };
		case 'down':
			return { tone: 'err', shape: 'square', label: 'Down' };
	}
}

export function doctorStatusLook(status: DoctorCheckStatus): StatusLook {
	switch (status) {
		case 'pass':
			return { tone: 'run', shape: 'circle', label: 'Pass' };
		case 'warn':
			return { tone: 'busy', shape: 'triangle', label: 'Warn' };
		case 'fail':
			return { tone: 'err', shape: 'square', label: 'Fail' };
	}
}
