// Typed API client for Computer-Use Automation (HITL takeover gates, trajectories,
// and headless background recordings). All domain types come from ./types (ts-rs).
import { queryString, request } from './client.js';
import type { HitlApproval } from './types/HitlApproval.js';
import type { HitlMachineState } from './types/HitlMachineState.js';
import type { HitlResumeRequest } from './types/HitlResumeRequest.js';
import type { HitlStatus } from './types/HitlStatus.js';
import type { StartHeadlessRecordingRequest } from './types/StartHeadlessRecordingRequest.js';
import type { StartHeadlessRecordingResponse } from './types/StartHeadlessRecordingResponse.js';
import type { StopHeadlessRecordingResponse } from './types/StopHeadlessRecordingResponse.js';
import type { TrajectoryEvent } from './types/TrajectoryEvent.js';

export type {
	HitlApproval,
	HitlMachineState,
	HitlResumeRequest,
	HitlStatus,
	StartHeadlessRecordingRequest,
	StartHeadlessRecordingResponse,
	StopHeadlessRecordingResponse,
	TrajectoryEvent
};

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
