// Typed API client for detailed controller subsystem health checks (admins).
import { request } from './client.js';
import type { SystemHealthReport } from './types/SystemHealthReport.js';

export const systemApi = {
	health: (signal?: AbortSignal) =>
		request<SystemHealthReport>('GET', '/system/health', undefined, signal)
};
