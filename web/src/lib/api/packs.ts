// Typed API client for ADR-0008 Generic Software Packs, Profiles, Artifacts, Machine Packs, and Runbooks.
import {
	errorFromResponse,
	LabApiError,
	NETWORK_ERROR,
	queryString,
	request,
	requestText
} from './client.js';
import type { CreatePackProfileRequest } from './types/CreatePackProfileRequest.js';
import type { CreatePackRequest } from './types/CreatePackRequest.js';
import type { CreateRunbookRequest } from './types/CreateRunbookRequest.js';
import type { DownloadPackArtifactRequest } from './types/DownloadPackArtifactRequest.js';
import type { GuidedPackCompleteRequest } from './types/GuidedPackCompleteRequest.js';
import type { GuidedStepTickRequest } from './types/GuidedStepTickRequest.js';
import type { ImportTomlRequest } from './types/ImportTomlRequest.js';
import type { InstallPackRequest } from './types/InstallPackRequest.js';
import type { Job } from './types/Job.js';
import type { MachinePackDetail } from './types/MachinePackDetail.js';
import type { OsFamily } from './types/OsFamily.js';
import type { PackArtifactInfo } from './types/PackArtifactInfo.js';
import type { PackProfile } from './types/PackProfile.js';
import type { PackSyncResponse } from './types/PackSyncResponse.js';
import type { RevealPackSecretResponse } from './types/RevealPackSecretResponse.js';
import type { RunbookRunResult } from './types/RunbookRunResult.js';
import type { RunbookScript } from './types/RunbookScript.js';
import type { RunPackActionRequest } from './types/RunPackActionRequest.js';
import type { RunRunbookRequest } from './types/RunRunbookRequest.js';
import type { SoftwarePack } from './types/SoftwarePack.js';
import type { SoftwarePackSummary } from './types/SoftwarePackSummary.js';
import type { UpdatePackProfileRequest } from './types/UpdatePackProfileRequest.js';
import type { UpdatePackRequest } from './types/UpdatePackRequest.js';
import type { UpdateRunbookRequest } from './types/UpdateRunbookRequest.js';
import { DEFAULT_PART_SIZE_BYTES, uploadArtifact, type UploadProgress } from './uploads.js';

const enc = encodeURIComponent;

export const packsApi = {
	// Software Packs
	listPacks: (signal?: AbortSignal) =>
		request<SoftwarePackSummary[]>('GET', '/packs', undefined, signal),
	getPack: (id: string, signal?: AbortSignal) =>
		request<SoftwarePack>('GET', `/packs/${enc(id)}`, undefined, signal),
	createPack: (req: CreatePackRequest) =>
		request<SoftwarePack, CreatePackRequest>('POST', '/packs', req),
	updatePack: (id: string, req: UpdatePackRequest) =>
		request<SoftwarePack, UpdatePackRequest>('PATCH', `/packs/${enc(id)}`, req),
	deletePack: (id: string) => request<void>('DELETE', `/packs/${enc(id)}`),
	importPackToml: (toml: string) =>
		request<SoftwarePack, ImportTomlRequest>('POST', '/packs/import', { toml }),
	exportPackToml: (id: string, signal?: AbortSignal) =>
		requestText(`/packs/${enc(id)}/export`, signal),
	syncPacks: () => request<PackSyncResponse>('POST', '/packs/sync'),
	downloadPackArtifact: (packId: string, os: OsFamily, req: DownloadPackArtifactRequest = {}) =>
		request<PackArtifactInfo, DownloadPackArtifactRequest>(
			'POST',
			`/packs/${enc(packId)}/artifacts/${enc(os)}/download`,
			req
		),

	// Pack Profiles
	listProfiles: (packId?: string, signal?: AbortSignal) =>
		request<PackProfile[]>(
			'GET',
			`/pack-profiles${queryString(packId ? { pack_id: packId } : undefined)}`,
			undefined,
			signal
		),
	getProfile: (id: string, signal?: AbortSignal) =>
		request<PackProfile>('GET', `/pack-profiles/${enc(id)}`, undefined, signal),
	createProfile: (req: CreatePackProfileRequest) =>
		request<PackProfile, CreatePackProfileRequest>('POST', '/pack-profiles', req),
	updateProfile: (id: string, req: UpdatePackProfileRequest) =>
		request<PackProfile, UpdatePackProfileRequest>('PATCH', `/pack-profiles/${enc(id)}`, req),
	deleteProfile: (id: string) => request<void>('DELETE', `/pack-profiles/${enc(id)}`),
	revealSecret: (profileId: string, key: string) =>
		request<RevealPackSecretResponse>(
			'POST',
			`/pack-profiles/${enc(profileId)}/secrets/${enc(key)}/reveal`
		),
	downloadProfileArtifact: (
		profileId: string,
		os: OsFamily,
		req: DownloadPackArtifactRequest = {}
	) =>
		request<PackArtifactInfo, DownloadPackArtifactRequest>(
			'POST',
			`/pack-profiles/${enc(profileId)}/artifacts/${enc(os)}/download`,
			req
		),

	// Per-machine software packs
	listMachinePacks: (machineId: string, signal?: AbortSignal) =>
		request<MachinePackDetail[]>('GET', `/machines/${enc(machineId)}/packs`, undefined, signal),
	installPack: (machineId: string, packId: string, req: InstallPackRequest) =>
		request<Job, InstallPackRequest>(
			'POST',
			`/machines/${enc(machineId)}/packs/${enc(packId)}/install`,
			req
		),
	uninstallPack: (machineId: string, packId: string) =>
		request<Job>('POST', `/machines/${enc(machineId)}/packs/${enc(packId)}/uninstall`),
	checkPack: (machineId: string, packId: string) =>
		request<Job>('POST', `/machines/${enc(machineId)}/packs/${enc(packId)}/check`),
	collectPackLogs: (machineId: string, packId: string) =>
		request<Job>('POST', `/machines/${enc(machineId)}/packs/${enc(packId)}/logs`),
	packLogsDownloadUrl: (machineId: string, packId: string, jobId: string) =>
		`/api/machines/${enc(machineId)}/packs/${enc(packId)}/logs/${enc(jobId)}`,
	guidedStep: (machineId: string, packId: string, req: GuidedStepTickRequest) =>
		request<MachinePackDetail, GuidedStepTickRequest>(
			'POST',
			`/machines/${enc(machineId)}/packs/${enc(packId)}/guided-step`,
			req
		),
	guidedComplete: (machineId: string, packId: string, req: GuidedPackCompleteRequest) =>
		request<MachinePackDetail, GuidedPackCompleteRequest>(
			'POST',
			`/machines/${enc(machineId)}/packs/${enc(packId)}/guided-complete`,
			req
		),
	runPackAction: (
		machineId: string,
		packId: string,
		actionSlug: string,
		req: RunPackActionRequest = { params: {} }
	) =>
		request<Job, RunPackActionRequest>(
			'POST',
			`/machines/${enc(machineId)}/packs/${enc(packId)}/actions/${enc(actionSlug)}`,
			req
		),

	// Standalone Runbooks
	listRunbooks: (signal?: AbortSignal) =>
		request<RunbookScript[]>('GET', '/runbooks', undefined, signal),
	getRunbook: (id: string, signal?: AbortSignal) =>
		request<RunbookScript>('GET', `/runbooks/${enc(id)}`, undefined, signal),
	createRunbook: (req: CreateRunbookRequest) =>
		request<RunbookScript, CreateRunbookRequest>('POST', '/runbooks', req),
	updateRunbook: (id: string, req: UpdateRunbookRequest) =>
		request<RunbookScript, UpdateRunbookRequest>('PATCH', `/runbooks/${enc(id)}`, req),
	deleteRunbook: (id: string) => request<void>('DELETE', `/runbooks/${enc(id)}`),
	importRunbookToml: (toml: string) =>
		request<RunbookScript, ImportTomlRequest>('POST', '/runbooks/import', { toml }),
	exportRunbookToml: (id: string, signal?: AbortSignal) =>
		requestText(`/runbooks/${enc(id)}/export`, signal),
	runRunbook: (machineId: string, slug: string, req: RunRunbookRequest = { params: {} }) =>
		request<Job, RunRunbookRequest>(
			'POST',
			`/machines/${enc(machineId)}/runbooks/${enc(slug)}/run`,
			req
		),
	getRunbookResult: (machineId: string, jobId: string, signal?: AbortSignal) =>
		request<RunbookRunResult>(
			'GET',
			`/machines/${enc(machineId)}/runbooks/runs/${enc(jobId)}`,
			undefined,
			signal
		),
	runbookBundleUrl: (machineId: string, jobId: string) =>
		`/api/machines/${enc(machineId)}/runbooks/bundles/${enc(jobId)}`
};

/**
 * Upload a pack or profile installer artifact.
 * Uses direct `PUT` for files < 64 MiB and automatically switches to the resumable 64 MiB
 * multipart/chunked upload endpoint (`/api/packs/uploads/*`) for larger files (or when forced).
 */
export async function uploadPackOrProfileArtifact(opts: {
	packId: string;
	profileId?: string;
	os: OsFamily;
	file: File;
	onProgress?: (p: UploadProgress) => void;
	signal?: AbortSignal;
	forceResumable?: boolean;
}): Promise<PackArtifactInfo> {
	const { packId, profileId, os, file, onProgress, signal, forceResumable = false } = opts;
	if (forceResumable || file.size >= DEFAULT_PART_SIZE_BYTES) {
		return uploadArtifact<PackArtifactInfo>({
			endpoint: '/packs/uploads',
			file,
			start: {
				purpose: 'pack_artifact',
				pack_id: packId,
				...(profileId ? { profile_id: profileId } : {}),
				os,
				file_name: file.name
			},
			onProgress,
			signal
		});
	}

	onProgress?.({
		loaded: 0,
		total: file.size,
		part: 1,
		totalParts: 1,
		phase: 'uploading'
	});
	const path = profileId
		? `/api/pack-profiles/${enc(profileId)}/artifacts/${enc(os)}?file_name=${enc(file.name)}`
		: `/api/packs/${enc(packId)}/artifacts/${enc(os)}?file_name=${enc(file.name)}`;
	let res: Response;
	try {
		res = await fetch(path, {
			method: 'PUT',
			headers: { 'content-type': 'application/octet-stream' },
			body: file,
			redirect: 'manual',
			signal
		});
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new LabApiError(0, { ...NETWORK_ERROR });
	}
	if (!res.ok) throw await errorFromResponse(res);
	onProgress?.({
		loaded: file.size,
		total: file.size,
		part: 1,
		totalParts: 1,
		phase: 'completing'
	});
	return (await res.json()) as PackArtifactInfo;
}
