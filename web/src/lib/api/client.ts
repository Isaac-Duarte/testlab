// Typed client for labd's JSON API. Every shape comes from the generated types in ./types
// (ts-rs, from lab-core): don't hand-write API types here.
import type { ApiError } from './types/ApiError.js';
import type { ApiToken } from './types/ApiToken.js';
import type { AttachedMedia } from './types/AttachedMedia.js';
import type { AttachMediaRequest } from './types/AttachMediaRequest.js';
import type { AttachWifiRequest } from './types/AttachWifiRequest.js';
import type { CreateTokenRequest } from './types/CreateTokenRequest.js';
import type { CreateTokenResponse } from './types/CreateTokenResponse.js';
import type { EjectMediaRequest } from './types/EjectMediaRequest.js';
import type { OpenConsoleRequest } from './types/OpenConsoleRequest.js';
import type { OpenConsoleResponse } from './types/OpenConsoleResponse.js';
import type { ConsoleRecording } from './types/ConsoleRecording.js';
import type { AuditEntry } from './types/AuditEntry.js';
import type { AuditPage } from './types/AuditPage.js';
import type { AuditQuery } from './types/AuditQuery.js';
import type { BuildImageRequest } from './types/BuildImageRequest.js';
import type { CatalogResponse } from './types/CatalogResponse.js';
import type { CloneMachineRequest } from './types/CloneMachineRequest.js';
import type { CreateMachineRequest } from './types/CreateMachineRequest.js';
import type { CreateMachineResponse } from './types/CreateMachineResponse.js';
import type { CreateMachinesRequest } from './types/CreateMachinesRequest.js';
import type { CreateMachinesResponse } from './types/CreateMachinesResponse.js';
import type { BatteryOptions } from './types/BatteryOptions.js';
import type { BatteryStateResponse } from './types/BatteryStateResponse.js';
import type { NetworkCondition } from './types/NetworkCondition.js';
import type { NetworkOptions } from './types/NetworkOptions.js';
import type { PatchBatteryRequest } from './types/PatchBatteryRequest.js';
import type { PatchThermalRequest } from './types/PatchThermalRequest.js';
import type { SetBatteryRequest } from './types/SetBatteryRequest.js';
import type { SetThermalRequest } from './types/SetThermalRequest.js';
import type { ThermalOptions } from './types/ThermalOptions.js';
import type { ThermalStateResponse } from './types/ThermalStateResponse.js';
import type { MachineWifiResponse } from './types/MachineWifiResponse.js';
import type { WifiOptions } from './types/WifiOptions.js';
import type { PageQuery } from './types/PageQuery.js';
import type { CreateSnapshotRequest } from './types/CreateSnapshotRequest.js';
import type { DeleteMachineRequest } from './types/DeleteMachineRequest.js';
import type { DownloadImageRequest } from './types/DownloadImageRequest.js';
import type { Health } from './types/Health.js';
import type { HostCapacity } from './types/HostCapacity.js';
import type { Image } from './types/Image.js';
import type { Job } from './types/Job.js';
import type { JobLogLine } from './types/JobLogLine.js';
import type { JobLogQuery } from './types/JobLogQuery.js';
import type { JobsPage } from './types/JobsPage.js';
import type { JobsQuery } from './types/JobsQuery.js';
import type { KeepRunningRequest } from './types/KeepRunningRequest.js';
import type { LifecycleSettings } from './types/LifecycleSettings.js';
import type { ListMachinesQuery } from './types/ListMachinesQuery.js';
import type { Machine } from './types/Machine.js';
import type { MachineLogin } from './types/MachineLogin.js';
import type { MakeImageRequest } from './types/MakeImageRequest.js';
import type { MakeImageResponse } from './types/MakeImageResponse.js';
import type { UpdateImageRequest } from './types/UpdateImageRequest.js';
import type { PutSettingRequest } from './types/PutSettingRequest.js';
import type { RegisterImageRequest } from './types/RegisterImageRequest.js';
import type { ResizeMachineRequest } from './types/ResizeMachineRequest.js';
import type { RestoreMachineRequest } from './types/RestoreMachineRequest.js';
import type { SetExpiryRequest } from './types/SetExpiryRequest.js';
import type { Setting } from './types/Setting.js';
import type { Snapshot } from './types/Snapshot.js';
import type { StopRequest } from './types/StopRequest.js';
import type { UpdateHostRequest } from './types/UpdateHostRequest.js';
import type { UpdateLifecycleRequest } from './types/UpdateLifecycleRequest.js';
import type { TeamSettings } from './types/TeamSettings.js';
import type { UpdateTeamSettingsRequest } from './types/UpdateTeamSettingsRequest.js';
import type { UpdateMachineRequest } from './types/UpdateMachineRequest.js';
import type { UpdateUserRequest } from './types/UpdateUserRequest.js';
import type { User } from './types/User.js';
import type { UserSummary } from './types/UserSummary.js';
import type { SetTourRequest } from './types/SetTourRequest.js';
import type { TourState } from './types/TourState.js';

/** Thrown for any failed request; carries the server's human message + hint. */
export class LabApiError extends Error {
	constructor(
		/** HTTP status; 0 when the request never got an answer (network down, labd stopped). */
		public status: number,
		public body: ApiError
	) {
		super(body.message);
		this.name = 'LabApiError';
	}
}

export const NETWORK_ERROR: ApiError = {
	code: 'network',
	message: 'Couldn’t reach Testlab',
	hint: 'Check your network connection, then try again. If it keeps happening, ask an admin to check that labd is running.'
};

export const SESSION_EXPIRED_ERROR: ApiError = {
	code: 'unauthenticated',
	message: 'Your session expired',
	hint: 'Sign in again to continue.'
};

/** True when a request failed because the user is signed out or their session expired. */
export function isUnauthenticated(err: unknown): boolean {
	return (
		err instanceof LabApiError &&
		(err.status === 401 || err.status === 302 || err.body.code === 'unauthenticated')
	);
}

type Fetch = typeof fetch;
let fetchImpl: Fetch = (...args) => fetch(...args);

/** For tests: swap the fetch implementation. */
export function setFetch(f: Fetch) {
	fetchImpl = f;
}

export function getFetch(): Fetch {
	return fetchImpl;
}

type Query = Record<string, string | number | boolean | undefined>;

export function queryString(q: Query | undefined): string {
	if (!q) return '';
	const p = new URLSearchParams();
	for (const [k, v] of Object.entries(q)) if (v !== undefined) p.set(k, String(v));
	const s = p.toString();
	return s ? `?${s}` : '';
}

/** Turn a non-2xx response into a LabApiError, tolerating bodies that aren't ApiError JSON. */
export async function errorFromResponse(res: Response): Promise<LabApiError> {
	// An upstream auth proxy or session gate may return a 302 redirect (seen as opaqueredirect
	// with redirect:'manual') when the browser session has expired.
	if (res.type === 'opaqueredirect' || res.status === 302) {
		return new LabApiError(401, { ...SESSION_EXPIRED_ERROR });
	}
	let body: ApiError | undefined;
	try {
		const json: unknown = await res.json();
		if (json && typeof json === 'object' && 'message' in json && typeof json.message === 'string') {
			const rec = json as Record<string, unknown>;
			const code =
				typeof rec.code === 'string' || typeof rec.code === 'number' ? String(rec.code) : 'unknown';
			body = {
				code,
				message: json.message,
				hint: typeof rec.hint === 'string' ? rec.hint : null,
				...(typeof rec.field === 'string' ? { field: rec.field } : {})
			};
		}
	} catch {
		// not JSON: a proxy error page, or labd isn't running behind the dev proxy
	}
	if (!body) {
		body =
			res.status === 401
				? { ...SESSION_EXPIRED_ERROR }
				: res.status >= 502 && res.status <= 504
					? { ...NETWORK_ERROR }
					: {
							code: 'http',
							message: `Testlab answered with an unexpected error (HTTP ${res.status})`,
							hint: 'Try again. If it keeps happening, ask an admin to check the labd logs.'
						};
	}
	return new LabApiError(res.status, body);
}

/** Shared `/api` fetch wrapper enforcing `redirect: 'manual'`, abort passthrough, and `LabApiError` mapping. */
export async function fetchChecked(path: string, init: RequestInit = {}): Promise<Response> {
	let res: Response;
	try {
		res = await fetchImpl(`/api${path}`, { redirect: 'manual', ...init });
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new LabApiError(0, { ...NETWORK_ERROR });
	}
	if (!res.ok) throw await errorFromResponse(res);
	return res;
}

export async function request<TRes, TReq = undefined>(
	method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE',
	path: string,
	body?: TReq,
	signal?: AbortSignal
): Promise<TRes> {
	const res = await fetchChecked(path, {
		method,
		signal,
		headers: body === undefined ? undefined : { 'content-type': 'application/json' },
		body: body === undefined ? undefined : JSON.stringify(body)
	});
	if (res.status === 204) return undefined as TRes;
	return (await res.json()) as TRes;
}

/** GET a plain-text body (e.g. a build log). */
export async function requestText(path: string, signal?: AbortSignal): Promise<string> {
	const res = await fetchChecked(path, { signal });
	return res.text();
}

/** GET a binary Blob body (e.g. a `.guac` session recording). */
export async function requestBlob(path: string, signal?: AbortSignal): Promise<Blob> {
	const res = await fetchChecked(path, { signal });
	return res.blob();
}

const get = <T>(path: string, signal?: AbortSignal) => request<T>('GET', path, undefined, signal);
const enc = encodeURIComponent;

export const api = {
	health: (signal?: AbortSignal) => get<Health>('/health', signal),

	me: (signal?: AbortSignal) => get<User>('/me', signal),
	tour: (signal?: AbortSignal) => get<TourState>('/me/tour', signal),
	putTour: (req: SetTourRequest) => request<TourState, SetTourRequest>('PUT', '/me/tour', req),
	tokens: (signal?: AbortSignal) => get<ApiToken[]>('/tokens', signal),
	createToken: (req: CreateTokenRequest) =>
		request<CreateTokenResponse, CreateTokenRequest>('POST', '/tokens', req),
	revokeToken: (id: string) => request<void>('DELETE', `/tokens/${enc(id)}`),
	users: (signal?: AbortSignal) => get<User[]>('/users', signal),
	userDirectory: (signal?: AbortSignal) => get<UserSummary[]>('/users/directory', signal),
	updateUser: (id: string, req: UpdateUserRequest) =>
		request<User, UpdateUserRequest>('PATCH', `/users/${enc(id)}`, req),
	audit: (q: AuditQuery = {}, signal?: AbortSignal) =>
		get<AuditEntry[]>(`/audit${queryString(q)}`, signal),
	/** The quota new members get and how long the audit log is kept: everyone reads, admins change. */
	teamSettings: (signal?: AbortSignal) => get<TeamSettings>('/team/settings', signal),
	updateTeamSettings: (req: UpdateTeamSettingsRequest) =>
		request<TeamSettings, UpdateTeamSettingsRequest>('PATCH', '/team/settings', req),

	capacity: (signal?: AbortSignal) => get<HostCapacity>('/host/capacity', signal),
	updateHost: (req: UpdateHostRequest) =>
		request<HostCapacity, UpdateHostRequest>('PATCH', '/host', req),
	/** Expiry and idle auto-stop: everyone reads, admins change. */
	lifecycle: (signal?: AbortSignal) => get<LifecycleSettings>('/host/lifecycle', signal),
	updateLifecycle: (req: UpdateLifecycleRequest) =>
		request<LifecycleSettings, UpdateLifecycleRequest>('PATCH', '/host/lifecycle', req),

	setting: (key: string, signal?: AbortSignal) => get<Setting>(`/settings/${enc(key)}`, signal),
	putSetting: (key: string, value: string) =>
		request<Setting, PutSettingRequest>('PUT', `/settings/${enc(key)}`, { value }),

	/** Machines visible to the caller, with optional node, group, and tag filters. */
	machines: (q: ListMachinesQuery = { all: false }, signal?: AbortSignal) =>
		get<Machine[]>(
			`/machines${queryString({
				...(q.all ? { all: true } : {}),
				...(q.node_id ? { node_id: q.node_id } : {}),
				...(q.group_id ? { group_id: q.group_id } : {}),
				...(q.tag ? { tag: q.tag } : {})
			})}`,
			signal
		),
	machine: (id: string, signal?: AbortSignal) => get<Machine>(`/machines/${enc(id)}`, signal),
	createMachine: (req: CreateMachineRequest) =>
		request<CreateMachineResponse, CreateMachineRequest>('POST', '/machines', req),
	/** 2-10 machines named NAME-1 to NAME-N; quota and host RAM are checked for all first. */
	createMachines: (req: CreateMachinesRequest) =>
		request<CreateMachinesResponse, CreateMachinesRequest>('POST', '/machines/batch', req),
	/** Presets, bounds of custom values, and what this host can apply. */
	networkOptions: (signal?: AbortSignal) => get<NetworkOptions>('/network-conditions', signal),
	/** Change the network condition live (anyone who can use the machine). */
	setNetwork: (id: string, c: NetworkCondition) =>
		request<Machine, NetworkCondition>('PUT', `/machines/${enc(id)}/network`, c),
	/** Built-in thermal sensor presets, bounds, and cluster availability. */
	thermalPresets: (signal?: AbortSignal) => get<ThermalOptions>('/thermal-presets', signal),
	/** Inspect a machine's virtual thermal sensor state and hardware attachment. */
	getThermal: (id: string, signal?: AbortSignal) =>
		get<ThermalStateResponse>(`/machines/${enc(id)}/thermal`, signal),
	/** Replace a machine's virtual thermal sensor configuration (enable/disable, preset, sensors). */
	setThermal: (id: string, req: SetThermalRequest) =>
		request<ThermalStateResponse, SetThermalRequest>('PUT', `/machines/${enc(id)}/thermal`, req),
	/** Live-update one or more virtual thermal sensors or apply a preset. */
	patchThermal: (id: string, req: PatchThermalRequest) =>
		request<ThermalStateResponse, PatchThermalRequest>(
			'PATCH',
			`/machines/${enc(id)}/thermal`,
			req
		),
	/** Built-in virtual battery presets, bounds, and cluster availability. */
	getBatteryPresets: (signal?: AbortSignal) => get<BatteryOptions>('/battery-presets', signal),
	/** Inspect a machine's virtual battery state and hardware attachment. */
	getBattery: (id: string, signal?: AbortSignal) =>
		get<BatteryStateResponse>(`/machines/${enc(id)}/battery`, signal),
	/** Replace a machine's virtual battery configuration (enable/disable, preset, fields). */
	setBattery: (id: string, req: SetBatteryRequest) =>
		request<BatteryStateResponse, SetBatteryRequest>('PUT', `/machines/${enc(id)}/battery`, req),
	/** Live-update virtual battery state, AC power, health, or switch preset. */
	patchBattery: (id: string, req: PatchBatteryRequest) =>
		request<BatteryStateResponse, PatchBatteryRequest>(
			'PATCH',
			`/machines/${enc(id)}/battery`,
			req
		),
	/** Cluster-wide physical USB Wi-Fi adapters and availability. */
	getWifiAdapters: (signal?: AbortSignal) => get<WifiOptions>('/wifi-adapters', signal),
	/** Inspect a machine's attached USB Wi-Fi adapter and its node's adapter pool. */
	getWifi: (id: string, signal?: AbortSignal) =>
		get<MachineWifiResponse>(`/machines/${enc(id)}/wifi`, signal),
	/** Attach (or hot-plug) a physical USB Wi-Fi adapter from the machine's node. */
	attachWifi: (id: string, req: AttachWifiRequest) =>
		request<MachineWifiResponse, AttachWifiRequest>('PUT', `/machines/${enc(id)}/wifi`, req),
	/** Detach (or hot-unplug) any physical USB Wi-Fi adapter from the machine. */
	detachWifi: (id: string) => request<MachineWifiResponse>('DELETE', `/machines/${enc(id)}/wifi`),
	updateMachine: (id: string, req: UpdateMachineRequest) =>
		request<Machine, UpdateMachineRequest>('PATCH', `/machines/${enc(id)}`, req),
	startMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/start`),
	stopMachine: (id: string, req: StopRequest) =>
		request<Job, StopRequest>('POST', `/machines/${enc(id)}/stop`, req),
	hibernateMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/hibernate`),
	rebootMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/reboot`),
	/** Deletes itself this many days from now; null = never (owner or admin). */
	setExpiry: (id: string, days: number | null) =>
		request<Machine, SetExpiryRequest>('PUT', `/machines/${enc(id)}/expiry`, {
			expires_in_days: days
		}),
	/** Never stop it for being idle (owner or admin). */
	setKeepRunning: (id: string, on: boolean) =>
		request<Machine, KeepRunningRequest>('PUT', `/machines/${enc(id)}/keep-running`, {
			keep_running: on
		}),
	deleteMachine: (id: string, req: DeleteMachineRequest) =>
		request<Job, DeleteMachineRequest>('DELETE', `/machines/${enc(id)}`, req),
	/** Stop it, copy it (compressed) to the archive drive, remove it from the host (owner or admin). */
	archiveMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/archive`),
	/** Copy an archived machine back onto the host, optionally starting it (owner or admin). */
	restoreMachine: (id: string, req: RestoreMachineRequest = {}) =>
		request<Job, RestoreMachineRequest>('POST', `/machines/${enc(id)}/restore`, req),
	/** Change a machine's vCPU, RAM, and/or (grow-only) disk size (owner or admin). */
	resizeMachine: (id: string, req: ResizeMachineRequest) =>
		request<Job, ResizeMachineRequest>('POST', `/machines/${enc(id)}/resize`, req),
	/** Fork/clone a machine (or one of its snapshots) into a new independent machine. */
	cloneMachine: (id: string, req: CloneMachineRequest) =>
		request<CreateMachineResponse, CloneMachineRequest>('POST', `/machines/${enc(id)}/clone`, req),
	/** List virtual optical drive slots and mounted ISO(s) for a machine. */
	listMedia: (id: string, signal?: AbortSignal) =>
		get<AttachedMedia[]>(`/machines/${enc(id)}/media`, signal),
	/** Attach or swap a ready library ISO into a machine's virtual optical drive. */
	attachMedia: (id: string, req: AttachMediaRequest) =>
		request<Job, AttachMediaRequest>('POST', `/machines/${enc(id)}/media`, req),
	/** Eject an ISO from a machine's virtual optical drive. */
	ejectMedia: (id: string, req: EjectMediaRequest = {}) =>
		request<Machine, EjectMediaRequest>('POST', `/machines/${enc(id)}/media/eject`, req),

	snapshots: (id: string, signal?: AbortSignal) =>
		get<Snapshot[]>(`/machines/${enc(id)}/snapshots`, signal),
	createSnapshot: (id: string, req: CreateSnapshotRequest) =>
		request<Job, CreateSnapshotRequest>('POST', `/machines/${enc(id)}/snapshots`, req),
	revertSnapshot: (id: string, name: string) =>
		request<Job>('POST', `/machines/${enc(id)}/snapshots/${enc(name)}/revert`),
	deleteSnapshot: (id: string, name: string) =>
		request<Job>('DELETE', `/machines/${enc(id)}/snapshots/${enc(name)}`),

	jobs: (q: JobsQuery = {}, signal?: AbortSignal) => get<Job[]>(`/jobs${queryString(q)}`, signal),
	machineJobs: (id: string, q: PageQuery = {}, signal?: AbortSignal) =>
		get<JobsPage>(`/machines/${enc(id)}/jobs${queryString(q)}`, signal),
	machineAudit: (id: string, q: PageQuery = {}, signal?: AbortSignal) =>
		get<AuditPage>(`/machines/${enc(id)}/audit${queryString(q)}`, signal),
	job: (id: string, signal?: AbortSignal) => get<Job>(`/jobs/${enc(id)}`, signal),
	jobLog: (id: string, q: JobLogQuery = {}, signal?: AbortSignal) =>
		get<JobLogLine[]>(`/jobs/${enc(id)}/log${queryString(q)}`, signal),
	openConsole: (id: string, req: OpenConsoleRequest) =>
		request<OpenConsoleResponse, OpenConsoleRequest>('POST', `/machines/${enc(id)}/console`, req),
	/** Open the live screen of a running golden-image build (admins, human session). */
	openBuildConsole: (jobId: string, req: OpenConsoleRequest) =>
		request<OpenConsoleResponse, OpenConsoleRequest>(
			'POST',
			`/images/builds/${enc(jobId)}/console`,
			req
		),
	recordings: (machineId: string, signal?: AbortSignal) =>
		get<ConsoleRecording[]>(`/machines/${enc(machineId)}/recordings`, signal),
	recordingStreamUrl: (recordingId: string, download = false) =>
		`/api/recordings/${enc(recordingId)}/stream${download ? '?download=true' : ''}`,
	recordingBlob: (recordingId: string, signal?: AbortSignal) =>
		requestBlob(`/recordings/${enc(recordingId)}/stream`, signal),
	deleteRecording: (recordingId: string) =>
		request<void>('DELETE', `/recordings/${enc(recordingId)}`),
	cancelJob: (id: string) => request<Job>('POST', `/jobs/${enc(id)}/cancel`),

	/** What can be created right now (with the reason when not), size presets, supporting discs. */
	catalog: (signal?: AbortSignal) => get<CatalogResponse>('/catalog', signal),
	images: (signal?: AbortSignal) => get<Image[]>('/images', signal),
	downloadImage: (req: DownloadImageRequest) =>
		request<Job, DownloadImageRequest>('POST', '/images/download', req),
	registerImage: (req: RegisterImageRequest) =>
		request<Job, RegisterImageRequest>('POST', '/images/register', req),
	buildImage: (req: BuildImageRequest) =>
		request<Job, BuildImageRequest>('POST', '/images/build', req),
	deleteImage: (id: string) => request<void>('DELETE', `/images/${enc(id)}`),
	updateImage: (id: string, req: UpdateImageRequest) =>
		request<Image, UpdateImageRequest>('PATCH', `/images/${enc(id)}`, req),
	makeImage: (machineId: string, req: MakeImageRequest) =>
		request<MakeImageResponse, MakeImageRequest>(
			'POST',
			`/machines/${enc(machineId)}/make-image`,
			req
		),
	/** The full log of a golden-image build (admins, plain text). */
	buildLog: (jobId: string, signal?: AbortSignal) =>
		requestText(`/images/logs/${enc(jobId)}`, signal),
	/** The guest's local account. Every reveal is written to the audit log. */
	machineLogin: (id: string, signal?: AbortSignal) =>
		get<MachineLogin>(`/machines/${enc(id)}/login`, signal)
};
