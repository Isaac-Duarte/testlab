// Pure helpers for console recording playback and active viewer summaries.
import type { ActiveConsoleSession } from '#lib/api/types/ActiveConsoleSession.js';

export const PLAYBACK_SPEEDS = [0.5, 1, 2, 4] as const;
export type PlaybackSpeed = (typeof PLAYBACK_SPEEDS)[number];

/** Format milliseconds as `MM:SS` (or `H:MM:SS` for recordings >= 1 hour). */
export function formatPlaybackTime(ms: number): string {
	const totalSecs = Math.max(0, Math.floor(ms / 1000));
	const h = Math.floor(totalSecs / 3600);
	const m = Math.floor((totalSecs % 3600) / 60);
	const s = totalSecs % 60;
	const pad = (n: number) => String(n).padStart(2, '0');
	return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

/** Compact human duration for recording list rows ("42s", "3m 12s", "1h 05m"). */
export function formatRecordingDuration(secs: number | null): string {
	if (secs === null) return 'Recording…';
	const s = Math.max(0, Math.round(secs));
	if (s < 60) return `${s}s`;
	if (s < 3600) {
		const m = Math.floor(s / 60);
		const rem = s % 60;
		return rem > 0 ? `${m}m ${String(rem).padStart(2, '0')}s` : `${m}m`;
	}
	const h = Math.floor(s / 3600);
	const m = Math.floor((s % 3600) / 60);
	return m > 0 ? `${h}h ${String(m).padStart(2, '0')}m` : `${h}h`;
}

/** Scale factor that fits a `displayW × displayH` canvas cleanly inside `boxW × boxH`. */
export function computeFitScale(
	boxW: number,
	boxH: number,
	displayW: number,
	displayH: number
): number {
	if (boxW <= 0 || boxH <= 0 || displayW <= 0 || displayH <= 0) return 1;
	return Math.min(boxW / displayW, boxH / displayH);
}

/** Clamp a timeline seek target to `[0, durationMs]`. */
export function clampSeekPosition(posMs: number, durationMs: number): number {
	if (!Number.isFinite(posMs) || durationMs <= 0) return 0;
	return Math.min(durationMs, Math.max(0, Math.round(posMs)));
}

/** Advance playback position for non-1x speeds; returns `{ position, ended }`. */
export function advancePlaybackPosition(
	currentMs: number,
	elapsedRealMs: number,
	speed: PlaybackSpeed,
	durationMs: number
): { position: number; ended: boolean } {
	if (durationMs <= 0) return { position: 0, ended: true };
	const next = currentMs + Math.max(0, elapsedRealMs) * speed;
	if (next >= durationMs) return { position: durationMs, ended: true };
	return { position: Math.round(next), ended: false };
}

/** Short viewer count label ("1 viewer", "3 viewers") for active console badges. */
export function viewerCountLabel(sessions: readonly ActiveConsoleSession[] | undefined): string {
	const n = sessions?.length ?? 0;
	if (n === 0) return '';
	return n === 1 ? '1 viewer' : `${n} viewers`;
}

/** Tooltip text summarizing who is currently connected to a machine's console. */
export function viewerSummaryTooltip(
	sessions: readonly ActiveConsoleSession[] | undefined,
	nameOfLogin: (login: string) => string
): string {
	if (!sessions?.length) return '';
	return sessions
		.map((s) => {
			const who = nameOfLogin(s.user_login);
			const tags = [s.read_only ? 'read-only' : '', s.recording_id ? 'recording' : ''].filter(
				Boolean
			);
			return tags.length ? `${who} (${tags.join(', ')})` : who;
		})
		.join(', ');
}
