import { describe, expect, it } from 'vitest';
import type { ActiveConsoleSession } from '#lib/api/types/ActiveConsoleSession.js';
import {
	advancePlaybackPosition,
	clampSeekPosition,
	computeFitScale,
	formatPlaybackTime,
	formatRecordingDuration,
	viewerCountLabel,
	viewerSummaryTooltip
} from './recording-player.js';

describe('recording-player helpers', () => {
	it('formats playback timestamps in MM:SS and H:MM:SS', () => {
		expect(formatPlaybackTime(0)).toBe('00:00');
		expect(formatPlaybackTime(-500)).toBe('00:00');
		expect(formatPlaybackTime(5_400)).toBe('00:05');
		expect(formatPlaybackTime(125_000)).toBe('02:05');
		expect(formatPlaybackTime(3_661_000)).toBe('1:01:01');
	});

	it('formats recording durations for list rows', () => {
		expect(formatRecordingDuration(null)).toBe('Recording…');
		expect(formatRecordingDuration(0)).toBe('0s');
		expect(formatRecordingDuration(42)).toBe('42s');
		expect(formatRecordingDuration(60)).toBe('1m');
		expect(formatRecordingDuration(125)).toBe('2m 05s');
		expect(formatRecordingDuration(3720)).toBe('1h 02m');
	});

	it('computes fit scale and clamps seek positions', () => {
		expect(computeFitScale(640, 400, 1280, 800)).toBe(0.5);
		expect(computeFitScale(640, 200, 1280, 800)).toBe(0.25);
		expect(computeFitScale(0, 400, 1280, 800)).toBe(1);

		expect(clampSeekPosition(-10, 5000)).toBe(0);
		expect(clampSeekPosition(2500.4, 5000)).toBe(2500);
		expect(clampSeekPosition(9999, 5000)).toBe(5000);
	});

	it('advances playback positions at custom speeds and stops cleanly at end', () => {
		expect(advancePlaybackPosition(1000, 100, 2, 5000)).toEqual({
			position: 1200,
			ended: false
		});
		expect(advancePlaybackPosition(1000, 100, 0.5, 5000)).toEqual({
			position: 1050,
			ended: false
		});
		expect(advancePlaybackPosition(4900, 100, 2, 5000)).toEqual({
			position: 5000,
			ended: true
		});
	});

	it('summarizes active console viewers', () => {
		const sessions: ActiveConsoleSession[] = [
			{
				session_id: 's1',
				user_login: 'alice@example.com',
				read_only: false,
				protocol: 'vnc',
				recording_id: 'r1',
				started_at: '2026-12-10T10:00:00Z'
			},
			{
				session_id: 's2',
				user_login: 'bob@example.com',
				read_only: true,
				protocol: 'vnc',
				recording_id: null,
				started_at: '2026-12-10T10:01:00Z'
			}
		];
		expect(viewerCountLabel([])).toBe('');
		expect(viewerCountLabel(sessions.slice(0, 1))).toBe('1 viewer');
		expect(viewerCountLabel(sessions)).toBe('2 viewers');
		expect(viewerSummaryTooltip(sessions, (l) => l.split('@')[0] ?? l)).toBe(
			'alice (recording), bob (read-only)'
		);
	});
});
