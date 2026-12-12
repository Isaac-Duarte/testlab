import { readFileSync } from 'node:fs';
import { compile } from 'svelte/compiler';
import { render } from 'svelte/server';
import { describe, expect, it, vi } from 'vitest';
import type { TrajectoryEvent } from '#lib/api/cua.js';
import QueryTestWrapper from '#lib/test-query-wrapper.svelte';
import TrajectoryTimeline from './TrajectoryTimeline.svelte';
import {
	dispatchTrajectorySeek,
	findActiveTrajectorySeq,
	formatChangedRatio,
	trajectoryStatusLook
} from './trajectory.js';

const EVENT_1: TrajectoryEvent = {
	seq: 1,
	ts_ms: 1_765_500_000_000,
	guac_offset_ms: 1_200,
	actor: 'lab_cua1234',
	tool: 'guest_focus_window',
	intent: 'Bring the billing browser window to the front',
	args_redacted: { title: 'Billing Portal' },
	settled: true,
	changed_ratio: 0.148
};

const EVENT_2: TrajectoryEvent = {
	seq: 2,
	ts_ms: 1_765_500_008_000,
	guac_offset_ms: 9_500,
	actor: 'lab_cua1234',
	tool: 'guest_act',
	intent: 'Click Export CSV and wait for download toast',
	args_redacted: { step_count: 2 },
	settled: false,
	changed_ratio: 0.032
};

const EVENT_3: TrajectoryEvent = {
	seq: 3,
	ts_ms: 1_765_500_018_000,
	guac_offset_ms: 19_000,
	actor: 'lab_cua1234',
	tool: 'guest_wait_for',
	intent: 'Wait for confirmation modal',
	args_redacted: { kind: 'window' },
	error: 'Timed out waiting for confirmation window'
};

const EVENTS: TrajectoryEvent[] = [EVENT_1, EVENT_2, EVENT_3];

describe('TrajectoryTimeline helpers & SSR render', () => {
	it('tracks active trajectory step from playback position and formats changed ratios', () => {
		expect(findActiveTrajectorySeq(EVENTS, 0)).toBeNull();
		expect(findActiveTrajectorySeq(EVENTS, 1_200)).toBe(1);
		expect(findActiveTrajectorySeq(EVENTS, 9_499)).toBe(1);
		expect(findActiveTrajectorySeq(EVENTS, 9_500)).toBe(2);
		expect(findActiveTrajectorySeq(EVENTS, 25_000)).toBe(3);

		expect(formatChangedRatio(undefined)).toBe('');
		expect(formatChangedRatio(0)).toBe('0%');
		expect(formatChangedRatio(0.0005)).toBe('<0.1%');
		expect(formatChangedRatio(0.032)).toBe('3.2%');
		expect(formatChangedRatio(0.148)).toBe('15%');

		expect(trajectoryStatusLook(EVENT_1)).toEqual({
			tone: 'run',
			shape: 'circle',
			label: 'Settled'
		});
		expect(trajectoryStatusLook(EVENT_2)).toEqual({
			tone: 'busy',
			shape: 'bars',
			label: 'Unsettled'
		});
		expect(trajectoryStatusLook(EVENT_3)).toEqual({
			tone: 'err',
			shape: 'triangle',
			label: 'Failed'
		});
	});

	it('collapses cleanly (renders nothing) when a recording has 0 trajectory events', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: TrajectoryTimeline,
				props: { recordingId: 'rec-legacy', initialEvents: [] }
			}
		});
		expect(body.replace(/<!--[\s\S]*?-->/g, '').trim()).toBe('');
	});

	it('renders timestamps, tools, intents, status badges, changed %, and active step highlight', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: TrajectoryTimeline,
				props: { recordingId: 'rec-1', currentMs: 10_000, initialEvents: EVENTS }
			}
		});
		expect(body).toContain('Trajectory');
		expect(body).toContain('00:01');
		expect(body).toContain('00:09');
		expect(body).toContain('00:19');
		expect(body).toContain('guest_focus_window');
		expect(body).toContain('guest_act');
		expect(body).toContain('guest_wait_for');
		expect(body).toContain('Bring the billing browser window to the front');
		expect(body).toContain('Settled');
		expect(body).toContain('Unsettled');
		expect(body).toContain('Failed');
		expect(body).toContain('15% changed');
		expect(body).toContain('3.2% changed');
		expect(body).toContain('Timed out waiting for confirmation window');
		expect(body).toContain('aria-current="step"');
	});

	it('renders duplicate seq (and identical ts_ms) events cleanly with unique client each keys and zero compiler warnings', () => {
		const source = readFileSync(new URL('./TrajectoryTimeline.svelte', import.meta.url), 'utf8');
		const compiled = compile(source, {
			generate: 'client',
			filename: 'TrajectoryTimeline.svelte'
		});
		expect(compiled.warnings).toEqual([]);
		// Verify the compiled client keyed-each block incorporates the index so colliding seq/ts_ms
		// values can never trigger Svelte 5's runtime `each_key_duplicate` error.
		expect(compiled.js.code).toMatch(
			/\$\.each\([\s\S]*?\(ev, i\)\s*=>\s*`\$\{ev\.seq\}-\$\{ev\.ts_ms\}-\$\{i\}`/
		);

		const duplicateEvents: TrajectoryEvent[] = [
			EVENT_1,
			{
				...EVENT_2,
				seq: EVENT_1.seq,
				ts_ms: EVENT_1.ts_ms,
				intent: 'Concurrent second step with colliding seq'
			}
		];
		const { body } = render(QueryTestWrapper, {
			props: {
				component: TrajectoryTimeline,
				props: { recordingId: 'rec-dup', currentMs: 1_200, initialEvents: duplicateEvents }
			}
		});
		expect(body).toContain('Bring the billing browser window to the front');
		expect(body).toContain('Concurrent second step with colliding seq');
		expect(body).toContain('<span class="count num">2</span>');
		expect(body).toContain('aria-label="Automation trajectory timeline"');
		expect(body).toContain('tabindex="0"');
		expect(body).toContain('aria-label="Trajectory steps"');
	});

	it('renders fallback timestamp and Recorded badge when offset/settled are omitted', () => {
		const minimalEvent: TrajectoryEvent = {
			seq: 9,
			ts_ms: 1_765_500_030_000,
			actor: 'lab_cua1234',
			tool: 'guest_screenshot',
			args_redacted: {}
		};
		expect(trajectoryStatusLook(minimalEvent)).toEqual({
			tone: 'stop',
			shape: 'circle',
			label: 'Recorded'
		});
		const { body } = render(QueryTestWrapper, {
			props: {
				component: TrajectoryTimeline,
				props: { recordingId: 'rec-min', currentMs: 0, initialEvents: [minimalEvent] }
			}
		});
		expect(body).toContain('--:--');
		expect(body).toContain('Recorded');
		expect(body).toContain('guest_screenshot');
		expect(body).not.toContain('aria-current="step"');
	});

	it('dispatches click-to-seek callback with clamped guac_offset_ms and handles edge cases', () => {
		const onseek = vi.fn();
		const target = dispatchTrajectorySeek(EVENT_2, onseek);
		expect(target).toBe(9_500);
		expect(onseek).toHaveBeenCalledWith(9_500, EVENT_2);

		const fallback = dispatchTrajectorySeek({ ...EVENT_1, guac_offset_ms: undefined }, onseek);
		expect(fallback).toBe(0);
		expect(onseek).toHaveBeenLastCalledWith(0, expect.objectContaining({ seq: 1 }));

		expect(dispatchTrajectorySeek({ ...EVENT_1, guac_offset_ms: -42 })).toBe(0);
		expect(dispatchTrajectorySeek({ ...EVENT_1, guac_offset_ms: 1234.6 })).toBe(1235);
		expect(findActiveTrajectorySeq([], 5000)).toBeNull();
		expect(findActiveTrajectorySeq(EVENTS, Number.NaN)).toBeNull();
		expect(formatChangedRatio(Number.NaN)).toBe('');
		expect(formatChangedRatio(1.5)).toBe('100%');
	});
});
