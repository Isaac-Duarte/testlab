// Typed API client for data retention settings and manual pruning runs (admins).
import { request } from './client.js';
import type { RetentionSettings } from './types/RetentionSettings.js';
import type { UpdateRetentionRequest } from './types/UpdateRetentionRequest.js';

export interface RetentionRunReport {
	jobs_pruned?: number;
	recordings_pruned?: number;
	trajectories_pruned?: number;
	hitl_pruned?: number;
	webhook_deliveries_pruned?: number;
	orphan_blobs_pruned?: number;
}

export const retentionApi = {
	get: (signal?: AbortSignal) =>
		request<RetentionSettings>('GET', '/host/retention', undefined, signal),
	update: (req: UpdateRetentionRequest) =>
		request<RetentionSettings, UpdateRetentionRequest>('PATCH', '/host/retention', req),
	runNow: () => request<RetentionRunReport>('POST', '/host/retention/run')
};
