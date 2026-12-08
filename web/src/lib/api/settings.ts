// Org settings (ADR-0002 #12): admin-written help text and the like.
// Proposed endpoints: GET /api/settings/{key} -> { key, value, updated_at, updated_by }
//                     PUT /api/settings/{key} { value } (admin) -> same shape.
// They don't exist yet: a 404 reads as "not set" and saving reports that it arrives later.
import { LabApiError, request } from './client.js';

export interface Setting {
	key: string;
	value: string;
	updated_at: string | null;
	updated_by: string | null;
}

export type SettingKey = 'agent_code_help';

export async function getSetting(key: SettingKey, fallback: string): Promise<Setting & { stub: boolean }> {
	try {
		const s = await request<Setting>('GET', `/api/settings/${key}`);
		return { ...s, stub: false };
	} catch (e) {
		if (e instanceof LabApiError && (e.status === 404 || e.status === 405 || e.body.code === 'not_found')) {
			return { key, value: fallback, updated_at: null, updated_by: null, stub: true };
		}
		throw e;
	}
}

export async function putSetting(key: SettingKey, value: string): Promise<Setting> {
	try {
		return await request<Setting>('PUT', `/api/settings/${key}`, { value });
	} catch (e) {
		if (e instanceof LabApiError && (e.status === 404 || e.status === 405)) {
			throw new LabApiError(e.status, {
				code: 'unsupported',
				message: 'Saving arrives in a later release',
				hint: 'Testlab can’t store this text yet. Your edit stays in this page until you leave it.'
			});
		}
		throw e;
	}
}
