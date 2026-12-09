// Org settings (ADR-0002 #11, #12): admin-written help text. Everyone reads, admins write
// (GET/PUT /api/settings/{key}). A setting nobody has saved yet comes back with
// `updated_at: null`; we show our built-in default text for it.
import { api } from './client.js';
import type { Setting } from './types/Setting.js';

export type { Setting };

/** The keys labd knows (labd/src/api/settings.rs `KEYS`). */
export type SettingKey = 'agent_code_help' | 'team_contact';

export interface ShownSetting extends Setting {
	/** Never saved by an admin: `value` is the built-in default. */
	isDefault: boolean;
}

export function withDefault(s: Setting, fallback: string): ShownSetting {
	const isDefault = s.updated_at === null;
	return { ...s, value: isDefault ? fallback : s.value, isDefault };
}

export async function getSetting(key: SettingKey, fallback: string): Promise<ShownSetting> {
	return withDefault(await api.setting(key), fallback);
}

export async function putSetting(key: SettingKey, value: string): Promise<Setting> {
	return api.putSetting(key, value);
}
