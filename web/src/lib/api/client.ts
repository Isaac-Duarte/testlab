import type { ApiError } from './types/ApiError.js';

/** Thrown for any non-2xx response; carries the server's human message + hint. */
export class LabApiError extends Error {
	constructor(
		public status: number,
		public body: ApiError
	) {
		super(body.message);
	}
}

export async function api<T>(path: string, init: RequestInit = {}): Promise<T> {
	const res = await fetch(`/api${path}`, {
		...init,
		headers: { 'content-type': 'application/json', ...(init.headers ?? {}) }
	});
	if (!res.ok) {
		let body: ApiError;
		try {
			body = await res.json();
		} catch {
			body = { code: 'network', message: `Request failed (${res.status})`, hint: 'Check that labd is running.' };
		}
		throw new LabApiError(res.status, body);
	}
	return res.status === 204 ? (undefined as T) : res.json();
}
