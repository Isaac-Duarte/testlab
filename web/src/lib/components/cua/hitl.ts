// Pure helpers and action runners for the live HITL takeover and approval banner.
import { cuaApi, type HitlApproval, type HitlMachineState, type HitlStatus } from '#lib/api/cua.js';
import type { StatusLook } from '#lib/domain/status.js';

/** Return the active pending HITL approval pausing this machine, if any. */
export function activePendingApproval(
	state: HitlMachineState | undefined | null
): HitlApproval | null {
	if (!state) return null;
	if (state.active_approval_id) {
		const byId = state.approvals.find(
			(a) => a.id === state.active_approval_id && a.status === 'pending'
		);
		if (byId) return byId;
	}
	return state.approvals.find((a) => a.status === 'pending') ?? null;
}

/** Shape + tone + label for a HITL approval status (never colour alone). */
export function hitlStatusLook(status: HitlStatus, takenOver = false): StatusLook {
	switch (status) {
		case 'pending':
			return takenOver
				? { tone: 'busy', shape: 'bars', label: 'Operator in control' }
				: { tone: 'pause', shape: 'bars', label: 'Awaiting human' };
		case 'approved':
			return { tone: 'run', shape: 'circle', label: 'Approved' };
		case 'denied':
			return { tone: 'err', shape: 'triangle', label: 'Denied' };
		case 'expired':
			return { tone: 'stop', shape: 'square', label: 'Expired' };
	}
}

/** Trim an optional operator resolution note; empty strings become `undefined`. */
export function normalizeHitlNote(raw: string): string | undefined {
	const trimmed = raw.trim();
	return trimmed.length > 0 ? trimmed : undefined;
}

/** Acknowledge live console takeover for a pending HITL approval. */
export async function performHitlTakeover(
	machineId: string,
	approvalId: string,
	onSuccess?: (approval: HitlApproval) => void
): Promise<HitlApproval> {
	const updated = await cuaApi.takeoverHitl(machineId, approvalId);
	onSuccess?.(updated);
	return updated;
}

/** Resolve a pending HITL approval (`approved` or `denied`) with an optional audit note. */
export async function performHitlResume(
	machineId: string,
	approvalId: string,
	approved: boolean,
	rawNote = '',
	onSuccess?: (approval: HitlApproval) => void
): Promise<HitlApproval> {
	const note = normalizeHitlNote(rawNote);
	const updated = await cuaApi.resumeHitl(machineId, approvalId, {
		approved,
		...(note ? { note } : {})
	});
	onSuccess?.(updated);
	return updated;
}
