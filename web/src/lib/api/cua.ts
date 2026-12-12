// Typed API client for Computer-Use Automation (HITL takeover gates, trajectories,
// and headless background recordings). Core domain types come from ./types (ts-rs).
import { queryString, request } from './client.js';
import type { ConsoleProtocol } from './types/ConsoleProtocol.js';
import type { HitlApproval } from './types/HitlApproval.js';
import type { HitlStatus } from './types/HitlStatus.js';
import type { TrajectoryEvent } from './types/TrajectoryEvent.js';

export type { HitlApproval, HitlStatus, TrajectoryEvent };

/** Response body for `GET /api/machines/{id}/hitl`. */
export interface HitlMachineState {
	paused: boolean;
	active_approval_id?: string | null;
	verifier_locked: boolean;
	approvals: HitlApproval[];
}

/** Request body for `POST /api/machines/{id}/hitl/{approval_id}/resume`. */
export interface HitlResumeRequest {
	approved: boolean;
	note?: string;
}

/** Optional request body for `POST /api/machines/{id}/recordings/headless/start`. */
export interface StartHeadlessRecordingRequest {
	protocol?: ConsoleProtocol;
}

/** Response body for `POST /api/machines/{id}/recordings/headless/start`. */
export interface StartHeadlessRecordingResponse {
	recording_id: string;
	machine_id: string;
	protocol: ConsoleProtocol;
	started_at: string;
}

/** Response body for `POST /api/machines/{id}/recordings/headless/stop`. */
export interface StopHeadlessRecordingResponse {
	stopped: boolean;
	recording_id?: string | null;
}

const enc = encodeURIComponent;

/** Fetch active pause state and recent HITL approvals for a machine. */
export function getMachineHitl(id: string, signal?: AbortSignal): Promise<HitlMachineState> {
	return request<HitlMachineState>('GET', `/machines/${enc(id)}/hitl`, undefined, signal);
}

/** Human-only: acknowledge live console takeover for a pending HITL approval. */
export function takeoverHitl(machineId: string, approvalId: string): Promise<HitlApproval> {
	return request<HitlApproval>(
		'POST',
		`/machines/${enc(machineId)}/hitl/${enc(approvalId)}/takeover`
	);
}

/** Human-only: resolve a pending HITL approval (`approved` or `denied`) and resume the agent. */
export function resumeHitl(
	machineId: string,
	approvalId: string,
	req: HitlResumeRequest
): Promise<HitlApproval> {
	return request<HitlApproval, HitlResumeRequest>(
		'POST',
		`/machines/${enc(machineId)}/hitl/${enc(approvalId)}/resume`,
		req
	);
}

/** Fetch chronological trajectory events synchronized with a `.guac` recording. */
export function getRecordingTrajectory(
	recordingId: string,
	limit?: number,
	signal?: AbortSignal
): Promise<TrajectoryEvent[]> {
	return request<TrajectoryEvent[]>(
		'GET',
		`/recordings/${enc(recordingId)}/trajectory${queryString({ limit })}`,
		undefined,
		signal
	);
}

/** Fetch recent chronological trajectory events for a machine. */
export function getMachineTrajectory(
	machineId: string,
	limit?: number,
	signal?: AbortSignal
): Promise<TrajectoryEvent[]> {
	return request<TrajectoryEvent[]>(
		'GET',
		`/machines/${enc(machineId)}/trajectory${queryString({ limit })}`,
		undefined,
		signal
	);
}

/** Start a background read-only `.guac` recording on a running machine. */
export function startHeadlessRecording(
	machineId: string,
	req?: StartHeadlessRecordingRequest
): Promise<StartHeadlessRecordingResponse> {
	return request<StartHeadlessRecordingResponse, StartHeadlessRecordingRequest | undefined>(
		'POST',
		`/machines/${enc(machineId)}/recordings/headless/start`,
		req
	);
}

/** Stop an active background `.guac` recording on a machine (idempotent). */
export function stopHeadlessRecording(machineId: string): Promise<StopHeadlessRecordingResponse> {
	return request<StopHeadlessRecordingResponse>(
		'POST',
		`/machines/${enc(machineId)}/recordings/headless/stop`
	);
}

export const cuaApi = {
	getMachineHitl,
	takeoverHitl,
	resumeHitl,
	getRecordingTrajectory,
	getMachineTrajectory,
	startHeadlessRecording,
	stopHeadlessRecording
};
