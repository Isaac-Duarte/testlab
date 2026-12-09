// labd's agent endpoints (WP-11): agent profiles (admins edit, everyone lists) and the
// agent on one machine. Long operations answer 202 + Job, followed by #lib/data/jobs.
import { errorFromResponse, LabApiError, NETWORK_ERROR, request } from './client.js';
import type { AgentProfile } from './types/AgentProfile.js';
import type { CreateAgentProfileRequest } from './types/CreateAgentProfileRequest.js';
import type { GuidedCompleteRequest } from './types/GuidedCompleteRequest.js';
import type { GuidedStepRequest } from './types/GuidedStepRequest.js';
import type { InstallAgentRequest } from './types/InstallAgentRequest.js';
import type { Job } from './types/Job.js';
import type { MachineAgent } from './types/MachineAgent.js';
import type { OsFamily } from './types/OsFamily.js';
import type { RevealCodeResponse } from './types/RevealCodeResponse.js';
import type { UpdateAgentProfileRequest } from './types/UpdateAgentProfileRequest.js';

const enc = encodeURIComponent;

export const agentApi = {
	profiles: (signal?: AbortSignal) =>
		request<AgentProfile[]>('GET', '/agent-profiles', undefined, signal),
	profile: (id: string, signal?: AbortSignal) =>
		request<AgentProfile>('GET', `/agent-profiles/${enc(id)}`, undefined, signal),
	createProfile: (req: CreateAgentProfileRequest) =>
		request<AgentProfile, CreateAgentProfileRequest>('POST', '/agent-profiles', req),
	updateProfile: (id: string, req: UpdateAgentProfileRequest) =>
		request<AgentProfile, UpdateAgentProfileRequest>('PATCH', `/agent-profiles/${enc(id)}`, req),
	deleteProfile: (id: string) => request<void>('DELETE', `/agent-profiles/${enc(id)}`),
	/** Admins only; labd writes every call to the audit log. */
	revealCode: (id: string) =>
		request<RevealCodeResponse>('POST', `/agent-profiles/${enc(id)}/reveal-code`),

	machineAgent: (machineId: string, signal?: AbortSignal) =>
		request<MachineAgent>('GET', `/machines/${enc(machineId)}/agent`, undefined, signal),
	/** Admins: fetch the latest installer from the profile's download address and keep it. */
	downloadInstaller: (profileId: string, os: OsFamily) =>
		request<AgentProfile>('POST', `/agent-profiles/${enc(profileId)}/installers/${os}/download`),

	install: (machineId: string, profileId: string, startOnFirstBoot = false) =>
		request<Job, InstallAgentRequest>('POST', `/machines/${enc(machineId)}/agent/install`, {
			profile_id: profileId,
			start_on_first_boot: startOnFirstBoot
		}),
	uninstall: (machineId: string) =>
		request<Job>('POST', `/machines/${enc(machineId)}/agent/uninstall`),
	check: (machineId: string) => request<Job>('POST', `/machines/${enc(machineId)}/agent/check`),
	collectLogs: (machineId: string) =>
		request<Job>('POST', `/machines/${enc(machineId)}/agent/logs`),
	guidedStep: (machineId: string, profileId: string, index: number, done: boolean) =>
		request<MachineAgent, GuidedStepRequest>(
			'POST',
			`/machines/${enc(machineId)}/agent/guided-step`,
			{
				profile_id: profileId,
				index,
				done
			}
		),
	guidedComplete: (machineId: string, profileId: string) =>
		request<MachineAgent, GuidedCompleteRequest>(
			'POST',
			`/machines/${enc(machineId)}/agent/guided-complete`,
			{
				profile_id: profileId
			}
		)
};

/**
 * `PUT /api/agent-profiles/{id}/installers/{os}?file_name=…` with the raw file as the body.
 * XMLHttpRequest rather than fetch, for upload progress (installers run up to ~100 MB).
 */
export function uploadInstaller(
	profileId: string,
	os: OsFamily,
	file: File,
	onProgress?: (fraction: number) => void,
	signal?: AbortSignal
): Promise<AgentProfile> {
	return new Promise((resolve, reject) => {
		const xhr = new XMLHttpRequest();
		xhr.open(
			'PUT',
			`/api/agent-profiles/${enc(profileId)}/installers/${os}?file_name=${enc(file.name)}`
		);
		xhr.setRequestHeader('content-type', 'application/octet-stream');
		xhr.upload.onprogress = (e) => {
			if (e.lengthComputable) onProgress?.(e.loaded / e.total);
		};
		xhr.onload = async () => {
			if (xhr.status >= 200 && xhr.status < 300) {
				try {
					resolve(JSON.parse(xhr.responseText) as AgentProfile);
				} catch {
					reject(
						new LabApiError(xhr.status, {
							code: 'http',
							message: 'Testlab sent back something unexpected after the upload',
							hint: 'Refresh the page to see if the installer arrived.'
						})
					);
				}
				return;
			}
			reject(
				await errorFromResponse(
					new Response(xhr.responseText, {
						status: xhr.status,
						headers: { 'content-type': xhr.getResponseHeader('content-type') ?? '' }
					})
				)
			);
		};
		xhr.onerror = () => reject(new LabApiError(0, { ...NETWORK_ERROR }));
		xhr.onabort = () => reject(new DOMException('Upload cancelled', 'AbortError'));
		signal?.addEventListener('abort', () => xhr.abort());
		xhr.send(file);
	});
}
