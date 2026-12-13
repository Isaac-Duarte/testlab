// Typed API client for outbound alerting webhooks and delivery history (admin human sessions).
import { queryString, request } from './client.js';
import type { CreateWebhookRequest } from './types/CreateWebhookRequest.js';
import type { UpdateWebhookRequest } from './types/UpdateWebhookRequest.js';
import type { WebhookDelivery } from './types/WebhookDelivery.js';
import type { WebhookEndpoint } from './types/WebhookEndpoint.js';
import type { WebhookTestResponse } from './types/WebhookTestResponse.js';

const enc = encodeURIComponent;

export const webhooksApi = {
	list: (signal?: AbortSignal) => request<WebhookEndpoint[]>('GET', '/webhooks', undefined, signal),
	get: (id: string, signal?: AbortSignal) =>
		request<WebhookEndpoint>('GET', `/webhooks/${enc(id)}`, undefined, signal),
	create: (req: CreateWebhookRequest) =>
		request<WebhookEndpoint, CreateWebhookRequest>('POST', '/webhooks', req),
	update: (id: string, req: UpdateWebhookRequest) =>
		request<WebhookEndpoint, UpdateWebhookRequest>('PATCH', `/webhooks/${enc(id)}`, req),
	delete: (id: string) => request<void>('DELETE', `/webhooks/${enc(id)}`),
	test: (id: string) => request<WebhookTestResponse>('POST', `/webhooks/${enc(id)}/test`),
	deliveries: (id: string, limit?: number, signal?: AbortSignal) =>
		request<WebhookDelivery[]>(
			'GET',
			`/webhooks/${enc(id)}/deliveries${queryString(limit !== undefined ? { limit } : undefined)}`,
			undefined,
			signal
		)
};
