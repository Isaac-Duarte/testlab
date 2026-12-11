import { describe, expect, it } from 'vitest';
import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
import {
	choiceOf,
	conditionOf,
	netBadge,
	netLabel,
	shapingProblem,
	shapingSummary,
	unavailable
} from './network.js';

const opts: NetworkOptions = {
	presets: [
		{
			id: 'slow_wan',
			label: 'Slow WAN',
			summary: '300 ms ±20 ms, 2 Mbit/s',
			shaping: { delay_ms: 300, jitter_ms: 20, loss_pct: 0, rate_kbit: 2000 }
		}
	],
	limits: {
		max_delay_ms: 5000,
		max_jitter_ms: 1000,
		max_loss_pct: 50,
		min_rate_kbit: 64,
		max_rate_kbit: 1000000,
		max_group_len: 32
	},
	offline: { available: true, reason: null },
	isolated: { available: true, reason: null },
	slow: { available: false, reason: 'labd needs CAP_NET_ADMIN.' },
	nodes: []
};

describe('network conditions', () => {
	it('labels like labd', () => {
		expect(netLabel(undefined)).toBe('Normal');
		expect(netLabel({ mode: 'offline' })).toBe('Offline');
		expect(netLabel({ mode: 'isolated', group: 'lab1' })).toBe('Isolated (lab1)');
		expect(netLabel({ mode: 'slow', preset: 'slow_wan' }, opts.presets)).toBe(
			'Slow WAN (300 ms ±20 ms, 2 Mbit/s)'
		);
		expect(
			netLabel({
				mode: 'slow',
				shaping: { delay_ms: 0, jitter_ms: 0, loss_pct: 2.5, rate_kbit: 512 }
			})
		).toBe('Custom (2.5% loss, 512 kbit/s)');
		expect(shapingSummary({ delay_ms: 600, jitter_ms: 50, loss_pct: 0.5, rate_kbit: 10000 })).toBe(
			'600 ms ±50 ms, 0.5% loss, 10 Mbit/s'
		);
	});

	it('badges only when not normal', () => {
		expect(netBadge({ mode: 'normal' })).toBeNull();
		expect(netBadge({ mode: 'slow', preset: 'slow_wan' }, opts.presets)).toBe('Slow WAN');
		expect(
			netBadge({
				mode: 'slow',
				shaping: { delay_ms: 10, jitter_ms: 0, loss_pct: 0, rate_kbit: undefined }
			})
		).toBe('Slow network');
	});

	it('round-trips picker choices', () => {
		expect(choiceOf(conditionOf('preset:lossy'))).toBe('preset:lossy');
		expect(conditionOf('isolated', { group: '  ' })).toEqual({ mode: 'isolated' });
		expect(conditionOf('isolated', { group: ' lab1 ' })).toEqual({
			mode: 'isolated',
			group: 'lab1'
		});
		expect(choiceOf({ mode: 'offline' })).toBe('offline');
	});

	it('says what the host can’t do', () => {
		expect(unavailable('preset:slow_wan', opts)).toBe('labd needs CAP_NET_ADMIN.');
		expect(unavailable('offline', opts)).toBeNull();
		expect(unavailable('normal', opts)).toBeNull();
	});

	it('checks custom values', () => {
		const s = { delay_ms: 100, jitter_ms: 0, loss_pct: 0, rate_kbit: undefined };
		expect(shapingProblem(s, opts)).toBe('');
		expect(shapingProblem({ ...s, delay_ms: 9000 }, opts)).toMatch(/Latency/);
		expect(shapingProblem({ ...s, jitter_ms: 200 }, opts)).toMatch(/Jitter/);
		expect(shapingProblem({ ...s, loss_pct: 60 }, opts)).toMatch(/loss/);
		expect(shapingProblem({ ...s, rate_kbit: 10 }, opts)).toMatch(/Bandwidth/);
		expect(
			shapingProblem({ delay_ms: 0, jitter_ms: 0, loss_pct: 0, rate_kbit: undefined }, opts)
		).toMatch(/Set a/);
	});
});
