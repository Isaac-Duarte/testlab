// Agent profile admin actions: mutate profiles, installers, and registration codes while
// keeping the TanStack Query cache and user toasts in sync.
import { agentApi, uploadInstaller } from '#lib/api/agent.js';
import { toUiError } from '#lib/api/errors.js';
import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
import type { CreateAgentProfileRequest } from '#lib/api/types/CreateAgentProfileRequest.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { UpdateAgentProfileRequest } from '#lib/api/types/UpdateAgentProfileRequest.js';
import { fileSize, shortSha } from '#lib/domain/agent.js';
import { attempt } from './actions.js';
import { agentKeys } from './agent.svelte.js';
import { queryClient } from './query.js';
import { toasts } from './toasts.svelte.js';

function upsertProfileInCache(profile: AgentProfile) {
	queryClient.setQueryData<AgentProfile[]>(agentKeys.profiles, (old) =>
		old?.some((x) => x.id === profile.id)
			? old.map((x) => (x.id === profile.id ? profile : x))
			: [...(old ?? []), profile]
	);
}

/** Create a new agent profile and update the cache. Throws on error so the editor can highlight fields. */
export async function createAgentProfile(req: CreateAgentProfileRequest): Promise<AgentProfile> {
	const saved = await agentApi.createProfile(req);
	upsertProfileInCache(saved);
	toasts.success(`Profile “${saved.name}” saved`, 'Applies to new installs.');
	return saved;
}

/** Update an existing agent profile and update the cache. Throws on error so the editor can highlight fields. */
export async function updateAgentProfile(
	id: string,
	req: UpdateAgentProfileRequest
): Promise<AgentProfile> {
	const saved = await agentApi.updateProfile(id, req);
	upsertProfileInCache(saved);
	toasts.success(`Profile “${saved.name}” saved`, 'Applies to new installs.');
	return saved;
}

/** Delete an agent profile, evict it from the cache, and show feedback. */
export async function deleteAgentProfile(p: Pick<AgentProfile, 'id' | 'name'>): Promise<boolean> {
	try {
		await agentApi.deleteProfile(p.id);
	} catch (e) {
		const u = toUiError(e, `Couldn’t delete “${p.name}”`);
		toasts.error(u.title, u.detail, u.hint);
		return false;
	}
	queryClient.setQueryData<AgentProfile[]>(agentKeys.profiles, (old) =>
		old?.filter((x) => x.id !== p.id)
	);
	void queryClient.invalidateQueries({ queryKey: agentKeys.profiles });
	toasts.success(`Profile “${p.name}” deleted`);
	return true;
}

/** Reveal the stored registration code for a profile (audited by labd). */
export async function revealAgentProfileCode(id: string): Promise<string | undefined> {
	const res = await attempt(() => agentApi.revealCode(id), 'Couldn’t show the code');
	return res?.code;
}

/** Upload an installer binary for one OS on an existing profile and refresh the cache. */
export async function uploadAgentInstaller(
	profileId: string,
	os: OsFamily,
	file: File,
	onProgress?: (fraction: number) => void
): Promise<AgentProfile | undefined> {
	try {
		const saved = await uploadInstaller(profileId, os, file, onProgress);
		upsertProfileInCache(saved);
		toasts.success(`${file.name} uploaded`, 'Applies to new installs with this profile.');
		return saved;
	} catch (e) {
		const u = toUiError(e, `Couldn’t upload ${file.name}`);
		toasts.error(u.title, u.detail, u.hint);
		return undefined;
	}
}

/** Download the latest installer from the profile's saved download URL and refresh the cache. */
export async function downloadAgentInstaller(
	profileId: string,
	os: OsFamily,
	osName: string
): Promise<AgentProfile | undefined> {
	const saved = await attempt(
		() => agentApi.downloadInstaller(profileId, os),
		`Couldn’t download the ${osName} installer`
	);
	if (!saved) return undefined;
	upsertProfileInCache(saved);
	const f = saved.methods[os].installer;
	toasts.success(
		`Downloaded ${f?.file_name ?? 'the installer'}`,
		f ? `${fileSize(f.size_bytes)}, SHA-256 ${shortSha(f.sha256)}…` : undefined
	);
	return saved;
}
