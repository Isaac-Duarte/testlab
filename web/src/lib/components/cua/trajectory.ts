// Pure helpers for the synced CUA trajectory timeline.
import type { TrajectoryEvent } from '#lib/api/cua.js';
import type { StatusLook } from '#lib/domain/status.js';

/**
 * Find the active trajectory step's `seq` for the given recording playback position.
 * Returns the latest step whose `guac_offset_ms` is `<= positionMs`, or `null` if none.
 */
export function findActiveTrajectorySeq(
	events: readonly TrajectoryEvent[],
	positionMs: number
): number | null {
	if (!Number.isFinite(positionMs) || events.length === 0) return null;
	let activeSeq: number | null = null;
	let bestOffset = -1;
	for (const ev of events) {
		if (ev.guac_offset_ms === undefined || !Number.isFinite(ev.guac_offset_ms)) continue;
		if (ev.guac_offset_ms <= positionMs && ev.guac_offset_ms >= bestOffset) {
			bestOffset = ev.guac_offset_ms;
			activeSeq = ev.seq;
		}
	}
	return activeSeq;
}

/** Shape + tone + label for a trajectory event's outcome (never colour alone). */
export function trajectoryStatusLook(event: TrajectoryEvent): StatusLook {
	if (event.error) {
		return { tone: 'err', shape: 'triangle', label: 'Failed' };
	}
	if (event.settled === true) {
		return { tone: 'run', shape: 'circle', label: 'Settled' };
	}
	if (event.settled === false) {
		return { tone: 'busy', shape: 'bars', label: 'Unsettled' };
	}
	return { tone: 'stop', shape: 'circle', label: 'Recorded' };
}

/** Format a pixel-change fraction (`0.0..=1.0`) as a compact percentage ("12%", "0.4%", "<0.1%"). */
export function formatChangedRatio(ratio: number | undefined): string {
	if (typeof ratio !== 'number' || !Number.isFinite(ratio)) return '';
	const clamped = Math.min(1, Math.max(0, ratio));
	const pct = clamped * 100;
	if (pct > 0 && pct < 0.1) return '<0.1%';
	if (pct > 0 && pct < 10) return `${pct.toFixed(1)}%`;
	return `${Math.round(pct)}%`;
}

/** Resolve a trajectory step's playback seek target in milliseconds and invoke `onseek`. */
export function dispatchTrajectorySeek(
	event: TrajectoryEvent,
	onseek?: (offsetMs: number, event: TrajectoryEvent) => void
): number {
	const offset =
		event.guac_offset_ms !== undefined && Number.isFinite(event.guac_offset_ms)
			? Math.max(0, Math.round(event.guac_offset_ms))
			: 0;
	onseek?.(offset, event);
	return offset;
}
