// Pure helpers for multi-node fleet management, version skew badges, capabilities, and placement.
import type { NodeCapabilities } from '#lib/api/types/NodeCapabilities.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { NodeJoinTokenInfo } from '#lib/api/types/NodeJoinTokenInfo.js';
import type { NodeVersionStatus } from '#lib/api/types/NodeVersionStatus.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { StatusLook } from './status.js';

export function nodeStatusLook(node: Pick<NodeInfo, 'status' | 'draining'>): StatusLook {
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

export const CAPABILITY_LABELS: readonly [keyof NodeCapabilities, string][] = [
	['live_snapshots', 'Live snapshots'],
	['hibernate', 'Hibernate'],
	['net_offline', 'Offline net'],
	['net_isolated', 'Isolated net'],
	['net_slow_tc', 'Traffic shaping'],
	['flatten_disk', 'Base images'],
	['archive_export', 'Archives'],
	['domain_stats', 'Live stats']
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

/** Evaluate every registered node for creating a new machine of `os`. */
export function evaluateNodesForOs(nodes: NodeInfo[], os: OsFamily): NodeCompatibility[] {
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
