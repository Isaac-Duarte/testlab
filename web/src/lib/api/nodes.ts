// Typed API client for multi-node fleet management, telemetry, diagnostics, updates, and join tokens.
import { fetchChecked, queryString, request } from './client.js';
import type { CreateJoinTokenRequest } from './types/CreateJoinTokenRequest.js';
import type { CreateJoinTokenResponse } from './types/CreateJoinTokenResponse.js';
import type { DrainNodeVmsRequest } from './types/DrainNodeVmsRequest.js';
import type { DrainNodeVmsResponse } from './types/DrainNodeVmsResponse.js';
import type { EvictCacheRequest } from './types/EvictCacheRequest.js';
import type { EvictCacheResponse } from './types/EvictCacheResponse.js';
import type { Job } from './types/Job.js';
import type { NodeDoctorResponse } from './types/NodeDoctorResponse.js';
import type { NodeInfo } from './types/NodeInfo.js';
import type { NodeJoinTokenInfo } from './types/NodeJoinTokenInfo.js';
import type { NodeMetricsHistory } from './types/NodeMetricsHistory.js';
import type { NodeReleaseAsset } from './types/NodeReleaseAsset.js';
import type { NodeRolloutStatus } from './types/NodeRolloutStatus.js';
import type { NodeUpdateOverview } from './types/NodeUpdateOverview.js';
import type { NodeUpdatePolicy } from './types/NodeUpdatePolicy.js';
import type { StartNodeRolloutRequest } from './types/StartNodeRolloutRequest.js';
import type { TriggerNodeUpdateRequest } from './types/TriggerNodeUpdateRequest.js';
import type { UpdateNodeRequest } from './types/UpdateNodeRequest.js';
import type { UpdateNodeUpdatePolicyRequest } from './types/UpdateNodeUpdatePolicyRequest.js';
import type { WarmCacheRequest } from './types/WarmCacheRequest.js';
import type { WarmCacheResponse } from './types/WarmCacheResponse.js';

const enc = encodeURIComponent;

export async function getNodeUpdateOverview(signal?: AbortSignal): Promise<NodeUpdateOverview> {
	return request<NodeUpdateOverview>('GET', '/nodes/update-policy', undefined, signal);
}

export async function updateNodeUpdatePolicy(
	req: UpdateNodeUpdatePolicyRequest
): Promise<NodeUpdatePolicy> {
	return request<NodeUpdatePolicy, UpdateNodeUpdatePolicyRequest>(
		'PATCH',
		'/nodes/update-policy',
		req
	);
}

export async function triggerNodeUpdate(
	nodeId: string,
	req: TriggerNodeUpdateRequest = {}
): Promise<Job> {
	return request<Job, TriggerNodeUpdateRequest>('POST', `/nodes/${enc(nodeId)}/update`, req);
}

export async function startNodeRollout(
	req: StartNodeRolloutRequest = {}
): Promise<NodeRolloutStatus> {
	return request<NodeRolloutStatus, StartNodeRolloutRequest>('POST', '/nodes/updates/rollout', req);
}

export async function pauseNodeRollout(): Promise<NodeRolloutStatus> {
	return request<NodeRolloutStatus>('POST', '/nodes/updates/rollout/pause');
}

export async function resumeNodeRollout(): Promise<NodeRolloutStatus> {
	return request<NodeRolloutStatus>('POST', '/nodes/updates/rollout/resume');
}

export async function cancelNodeRollout(): Promise<NodeRolloutStatus> {
	return request<NodeRolloutStatus>('POST', '/nodes/updates/rollout/cancel');
}

export async function uploadNodeRelease(
	binaryFile: File,
	minisigFile: File,
	signal?: AbortSignal
): Promise<NodeReleaseAsset> {
	const form = new FormData();
	form.append('binary', binaryFile);
	form.append('minisig', minisigFile);
	const res = await fetchChecked('/nodes/releases', {
		method: 'POST',
		body: form,
		signal
	});
	return (await res.json()) as NodeReleaseAsset;
}

export async function deleteNodeRelease(version: string, targetTriple: string): Promise<void> {
	return request<void>('DELETE', `/nodes/releases/${enc(version)}/${enc(targetTriple)}`);
}

export const nodesApi = {
	list: (signal?: AbortSignal) => request<NodeInfo[]>('GET', '/nodes', undefined, signal),
	get: (id: string, signal?: AbortSignal) =>
		request<NodeInfo>('GET', `/nodes/${enc(id)}`, undefined, signal),
	update: (id: string, req: UpdateNodeRequest) =>
		request<NodeInfo, UpdateNodeRequest>('PATCH', `/nodes/${enc(id)}`, req),
	delete: (id: string, force = false) =>
		request<void>('DELETE', `/nodes/${enc(id)}${queryString(force ? { force: true } : undefined)}`),
	revoke: (id: string) => request<NodeInfo>('POST', `/nodes/${enc(id)}/revoke`),
	drainVms: (id: string, req: DrainNodeVmsRequest) =>
		request<DrainNodeVmsResponse, DrainNodeVmsRequest>('POST', `/nodes/${enc(id)}/drain-vms`, req),
	warmCache: (id: string, req: WarmCacheRequest) =>
		request<WarmCacheResponse, WarmCacheRequest>('POST', `/nodes/${enc(id)}/cache/warm`, req),
	evictCache: (id: string, req: EvictCacheRequest) =>
		request<EvictCacheResponse, EvictCacheRequest>('POST', `/nodes/${enc(id)}/cache/evict`, req),
	doctor: (id: string) => request<NodeDoctorResponse>('POST', `/nodes/${enc(id)}/doctor`),
	metrics: (id: string, limit?: number, signal?: AbortSignal) =>
		request<NodeMetricsHistory>(
			'GET',
			`/nodes/${enc(id)}/metrics${queryString(limit !== undefined ? { limit } : undefined)}`,
			undefined,
			signal
		),

	joinTokens: (signal?: AbortSignal) =>
		request<NodeJoinTokenInfo[]>('GET', '/nodes/join-tokens', undefined, signal),
	createJoinToken: (req: CreateJoinTokenRequest) =>
		request<CreateJoinTokenResponse, CreateJoinTokenRequest>('POST', '/nodes/join-tokens', req),
	deleteJoinToken: (id: string) => request<void>('DELETE', `/nodes/join-tokens/${enc(id)}`),

	getNodeUpdateOverview,
	updateNodeUpdatePolicy,
	triggerNodeUpdate,
	startNodeRollout,
	pauseNodeRollout,
	resumeNodeRollout,
	cancelNodeRollout,
	uploadNodeRelease,
	deleteNodeRelease
};
