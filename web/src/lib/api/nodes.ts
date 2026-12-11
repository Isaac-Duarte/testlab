// Typed API client for multi-node fleet management and one-time join tokens.
import { queryString, request } from './client.js';
import type { CreateJoinTokenRequest } from './types/CreateJoinTokenRequest.js';
import type { CreateJoinTokenResponse } from './types/CreateJoinTokenResponse.js';
import type { DrainNodeVmsRequest } from './types/DrainNodeVmsRequest.js';
import type { DrainNodeVmsResponse } from './types/DrainNodeVmsResponse.js';
import type { NodeInfo } from './types/NodeInfo.js';
import type { NodeJoinTokenInfo } from './types/NodeJoinTokenInfo.js';
import type { UpdateNodeRequest } from './types/UpdateNodeRequest.js';
import type { WarmCacheRequest } from './types/WarmCacheRequest.js';
import type { WarmCacheResponse } from './types/WarmCacheResponse.js';

const enc = encodeURIComponent;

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

	joinTokens: (signal?: AbortSignal) =>
		request<NodeJoinTokenInfo[]>('GET', '/nodes/join-tokens', undefined, signal),
	createJoinToken: (req: CreateJoinTokenRequest) =>
		request<CreateJoinTokenResponse, CreateJoinTokenRequest>('POST', '/nodes/join-tokens', req),
	deleteJoinToken: (id: string) => request<void>('DELETE', `/nodes/join-tokens/${enc(id)}`)
};
