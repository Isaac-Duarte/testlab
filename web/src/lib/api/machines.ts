// Typed API client for machine telemetry history, cross-node migration, and ownership transfer.
import { queryString, request } from './client.js';
import type { Job } from './types/Job.js';
import type { Machine } from './types/Machine.js';
import type { MachineMetricsHistory } from './types/MachineMetricsHistory.js';
import type { MoveMachineRequest } from './types/MoveMachineRequest.js';
import type { TransferMachineRequest } from './types/TransferMachineRequest.js';

const enc = encodeURIComponent;

export const machinesApi = {
	metrics: (id: string, limit?: number, signal?: AbortSignal) =>
		request<MachineMetricsHistory>(
			'GET',
			`/machines/${enc(id)}/metrics${queryString(limit !== undefined ? { limit } : undefined)}`,
			undefined,
			signal
		),
	move: (id: string, req: MoveMachineRequest) =>
		request<Job, MoveMachineRequest>('POST', `/machines/${enc(id)}/move`, req),
	transfer: (id: string, req: TransferMachineRequest) =>
		request<Machine, TransferMachineRequest>('POST', `/machines/${enc(id)}/transfer`, req)
};
