// Typed client for labd's JSON API. Every shape comes from the generated types in ./types
// (ts-rs, from lab-core): don't hand-write API types here.
import type { ApiError } from './types/ApiError.js';
import type { OpenConsoleRequest } from './types/OpenConsoleRequest.js';
import type { OpenConsoleResponse } from './types/OpenConsoleResponse.js';
import type { AuditEntry } from './types/AuditEntry.js';
import type { AuditQuery } from './types/AuditQuery.js';
import type { BuildImageRequest } from './types/BuildImageRequest.js';
import type { CatalogResponse } from './types/CatalogResponse.js';
import type { CreateMachineRequest } from './types/CreateMachineRequest.js';
import type { CreateMachineResponse } from './types/CreateMachineResponse.js';
import type { CreateMachinesRequest } from './types/CreateMachinesRequest.js';
import type { CreateMachinesResponse } from './types/CreateMachinesResponse.js';
import type { NetworkCondition } from './types/NetworkCondition.js';
import type { NetworkOptions } from './types/NetworkOptions.js';
import type { CreateSnapshotRequest } from './types/CreateSnapshotRequest.js';
import type { DeleteMachineRequest } from './types/DeleteMachineRequest.js';
import type { DownloadImageRequest } from './types/DownloadImageRequest.js';
import type { Health } from './types/Health.js';
import type { HostCapacity } from './types/HostCapacity.js';
import type { Image } from './types/Image.js';
import type { Job } from './types/Job.js';
import type { JobLogLine } from './types/JobLogLine.js';
import type { JobLogQuery } from './types/JobLogQuery.js';
import type { JobsQuery } from './types/JobsQuery.js';
import type { LifecycleSettings } from './types/LifecycleSettings.js';
import type { ListMachinesQuery } from './types/ListMachinesQuery.js';
import type { Machine } from './types/Machine.js';
import type { MachineLogin } from './types/MachineLogin.js';
import type { MakeImageRequest } from './types/MakeImageRequest.js';
import type { MakeImageResponse } from './types/MakeImageResponse.js';
import type { UpdateImageRequest } from './types/UpdateImageRequest.js';
import type { RegisterImageRequest } from './types/RegisterImageRequest.js';
import type { RestoreMachineRequest } from './types/RestoreMachineRequest.js';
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
	hint: 'Check your network and Tailscale connection, then try again. If it keeps happening, ask an admin to check that labd is running.'
};

type Fetch = typeof fetch;
let fetchImpl: Fetch = (...args) => fetch(...args);

/** For tests: swap the fetch implementation. */
export function setFetch(f: Fetch) {
	fetchImpl = f;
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
			res.status >= 502 && res.status <= 504
				? { ...NETWORK_ERROR }
				: {
						code: 'http',
						message: `Testlab answered with an unexpected error (HTTP ${res.status})`,
						hint: 'Try again. If it keeps happening, ask an admin to check the labd logs.'
					};
	}
	return new LabApiError(res.status, body);
}

export async function request<T>(
	method: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE',
	path: string,
	body?: unknown,
	signal?: AbortSignal
): Promise<T> {
	let res: Response;
	try {
		res = await fetchImpl(`/api${path}`, {
			method,
			signal,
			headers: body === undefined ? undefined : { 'content-type': 'application/json' },
			body: body === undefined ? undefined : JSON.stringify(body)
		});
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new LabApiError(0, { ...NETWORK_ERROR });
	}
	if (!res.ok) throw await errorFromResponse(res);
	if (res.status === 204) return undefined as T;
	return (await res.json()) as T;
}

/** GET a plain-text body (e.g. a build log). */
export async function requestText(path: string, signal?: AbortSignal): Promise<string> {
	let res: Response;
	try {
		res = await fetchImpl(`/api${path}`, { signal });
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new LabApiError(0, { ...NETWORK_ERROR });
	}
	if (!res.ok) throw await errorFromResponse(res);
	return res.text();
}

const get = <T>(path: string, signal?: AbortSignal) => request<T>('GET', path, undefined, signal);
const enc = encodeURIComponent;

/**
 * The original low-level call (path under /api, fetch-style init), kept callable so existing
 * code such as the dev console page works unchanged. New code uses the typed methods below.
 */
async function call<T>(path: string, init: RequestInit = {}): Promise<T> {
	let res: Response;
	try {
		res = await fetchImpl(`/api${path}`, {
			...init,
			headers: { 'content-type': 'application/json', ...(init.headers ?? {}) }
		});
	} catch (e) {
		if (e instanceof DOMException && e.name === 'AbortError') throw e;
		throw new LabApiError(0, { ...NETWORK_ERROR });
	}
	if (!res.ok) throw await errorFromResponse(res);
	if (res.status === 204) return undefined as T;
	return (await res.json()) as T;
}

export const api = Object.assign(call, {
	health: () => get<Health>('/health'),

	me: () => get<User>('/me'),
	tour: () => get<TourState>('/me/tour'),
	putTour: (req: SetTourRequest) => request<TourState>('PUT', '/me/tour', req),
	users: () => get<User[]>('/users'),
	updateUser: (id: string, req: UpdateUserRequest) =>
		request<User>('PATCH', `/users/${enc(id)}`, req),
	audit: (q: AuditQuery = {}) => get<AuditEntry[]>(`/audit${queryString(q)}`),
	/** The quota new members get and how long the audit log is kept: everyone reads, admins change. */
	teamSettings: () => get<TeamSettings>('/team/settings'),
	updateTeamSettings: (req: UpdateTeamSettingsRequest) =>
		request<TeamSettings>('PATCH', '/team/settings', req),

	capacity: () => get<HostCapacity>('/host/capacity'),
	updateHost: (req: UpdateHostRequest) => request<HostCapacity>('PATCH', '/host', req),
	/** Expiry and idle auto-stop: everyone reads, admins change. */
	lifecycle: () => get<LifecycleSettings>('/host/lifecycle'),
	updateLifecycle: (req: UpdateLifecycleRequest) =>
		request<LifecycleSettings>('PATCH', '/host/lifecycle', req),

	setting: (key: string) => get<Setting>(`/settings/${enc(key)}`),
	putSetting: (key: string, value: string) =>
		request<Setting>('PUT', `/settings/${enc(key)}`, { value }),

	/** Every machine: everyone sees the whole team's (ADR-0002 #2). `all` is ignored by labd. */
	machines: (q: ListMachinesQuery = { all: false }) =>
		get<Machine[]>(`/machines${queryString(q.all ? { all: true } : {})}`),
	machine: (id: string) => get<Machine>(`/machines/${enc(id)}`),
	createMachine: (req: CreateMachineRequest) =>
		request<CreateMachineResponse>('POST', '/machines', req),
	/** 2-10 machines named NAME-1 to NAME-N; quota and host RAM are checked for all first. */
	createMachines: (req: CreateMachinesRequest) =>
		request<CreateMachinesResponse>('POST', '/machines/batch', req),
	/** Presets, bounds of custom values, and what this host can apply. */
	networkOptions: () => get<NetworkOptions>('/network-conditions'),
	/** Change the network condition live (anyone who can use the machine). */
	setNetwork: (id: string, c: NetworkCondition) =>
		request<Machine>('PUT', `/machines/${enc(id)}/network`, c),
	updateMachine: (id: string, req: UpdateMachineRequest) =>
		request<Machine>('PATCH', `/machines/${enc(id)}`, req),
	startMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/start`),
	stopMachine: (id: string, req: StopRequest) =>
		request<Job>('POST', `/machines/${enc(id)}/stop`, req),
	rebootMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/reboot`),
	/** Deletes itself this many days from now; null = never (owner or admin). */
	setExpiry: (id: string, days: number | null) =>
		request<Machine>('PUT', `/machines/${enc(id)}/expiry`, { expires_in_days: days }),
	/** Never stop it for being idle (owner or admin). */
	setKeepRunning: (id: string, on: boolean) =>
		request<Machine>('PUT', `/machines/${enc(id)}/keep-running`, { keep_running: on }),
	deleteMachine: (id: string, req: DeleteMachineRequest) =>
		request<Job>('DELETE', `/machines/${enc(id)}`, req),
	/** Stop it, copy it (compressed) to the archive drive, remove it from the host (owner or admin). */
	archiveMachine: (id: string) => request<Job>('POST', `/machines/${enc(id)}/archive`),
	/** Copy an archived machine back onto the host, optionally starting it (owner or admin). */
	restoreMachine: (id: string, req: RestoreMachineRequest = {}) =>
		request<Job>('POST', `/machines/${enc(id)}/restore`, req),

	snapshots: (id: string) => get<Snapshot[]>(`/machines/${enc(id)}/snapshots`),
	createSnapshot: (id: string, req: CreateSnapshotRequest) =>
		request<Job>('POST', `/machines/${enc(id)}/snapshots`, req),
	revertSnapshot: (id: string, name: string) =>
		request<Job>('POST', `/machines/${enc(id)}/snapshots/${enc(name)}/revert`),
	deleteSnapshot: (id: string, name: string) =>
		request<Job>('DELETE', `/machines/${enc(id)}/snapshots/${enc(name)}`),

	jobs: (q: JobsQuery = {}) => get<Job[]>(`/jobs${queryString(q)}`),
	job: (id: string) => get<Job>(`/jobs/${enc(id)}`),
	jobLog: (id: string, q: JobLogQuery = {}) =>
		get<JobLogLine[]>(`/jobs/${enc(id)}/log${queryString(q)}`),
	openConsole: (id: string, req: OpenConsoleRequest) =>
		request<OpenConsoleResponse>('POST', `/machines/${enc(id)}/console`, req),
	cancelJob: (id: string) => request<Job>('POST', `/jobs/${enc(id)}/cancel`),

	/** What can be created right now (with the reason when not), size presets, supporting discs. */
	catalog: () => get<CatalogResponse>('/catalog'),
	images: () => get<Image[]>('/images'),
	downloadImage: (req: DownloadImageRequest) => request<Job>('POST', '/images/download', req),
	registerImage: (req: RegisterImageRequest) => request<Job>('POST', '/images/register', req),
	buildImage: (req: BuildImageRequest) => request<Job>('POST', '/images/build', req),
	deleteImage: (id: string) => request<void>('DELETE', `/images/${enc(id)}`),
	updateImage: (id: string, req: UpdateImageRequest) =>
		request<Image>('PATCH', `/images/${enc(id)}`, req),
	makeImage: (machineId: string, req: MakeImageRequest) =>
		request<MakeImageResponse>('POST', `/machines/${enc(machineId)}/make-image`, req),
	/** The full log of a golden-image build (admins, plain text). */
	buildLog: (jobId: string) => requestText(`/images/logs/${enc(jobId)}`),
	/** The guest's local account. Every reveal is written to the audit log. */
	machineLogin: (id: string) => get<MachineLogin>(`/machines/${enc(id)}/login`)
});
