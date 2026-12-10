import { describe, expect, it } from 'vitest';
import { machine } from '#lib/test-fixtures.js';
import {
	expiryChip,
	expiryDaysProblem,
	expiryDetail,
	expirySoon,
	expiryWhen,
	idleDetail,
	idleWarning,
	stoppedText
} from './lifecycle.js';

const on = { expiry_enabled: true, idle_stop_hours: 4, idle_action: 'hibernate' as const };
// Local time, so the calendar-day wording doesn't depend on the test machine's zone.
const now = new Date(2026, 11, 8, 10, 0, 0);
const at = (days: number, h = 10, min = 0) => new Date(2026, 11, 8 + days, h, min).toISOString();

describe('expiry wording', () => {
	it('today, tomorrow, in N days, by calendar day', () => {
		expect(expiryWhen(at(0, 14, 5), now)).toBe('today at 14:05');
		expect(expiryWhen(at(1, 9), now)).toBe('tomorrow');
		expect(expiryWhen(at(2, 1), now)).toBe('in 2 days');
		expect(expiryWhen(at(0, 9), now)).toBeNull();
	});

	it('card chip: only when labd will act on it', () => {
		expect(expiryChip(machine({ expires_at: at(1) }), on, now)).toBe('Deletes itself tomorrow');
		expect(expiryChip(machine({ expires_at: at(0, 9) }), on, now)).toBe('Deletes itself soon');
		expect(expiryChip(machine({ expires_at: null }), on, now)).toBeNull();
		expect(
			expiryChip(machine({ expires_at: at(1) }), { ...on, expiry_enabled: false }, now)
		).toBeNull();
		expect(expiryChip(machine({ expires_at: at(1), imported: true }), on, now)).toBeNull();
		expect(expiryChip(machine({ expires_at: at(1), state: 'archived' }), on, now)).toBeNull();
	});

	it('detail row', () => {
		expect(expiryDetail(machine({ expires_at: null }), on, now)).toBe('Never');
		expect(expiryDetail(machine({ expires_at: at(3) }), on, now)).toBe('11 Dec 2026, in 3 days');
		expect(
			expiryDetail(machine({ expires_at: at(3) }), { ...on, expiry_enabled: false }, now)
		).toBe('11 Dec 2026 (automatic deletion is off)');
		expect(expirySoon(machine({ expires_at: at(1, 9) }), now)).toBe(true);
		expect(expirySoon(machine({ expires_at: at(3) }), now)).toBe(false);
	});
});

describe('idle hibernate and stop wording', () => {
	const stopIn = (min: number) => new Date(now.getTime() + min * 60_000).toISOString();

	it('warns within the last hour only', () => {
		expect(idleWarning(machine({ idle_stop_at: stopIn(25) }), now)).toBe(
			'Hibernates in 25 min if idle'
		);
		expect(idleWarning(machine({ idle_stop_at: stopIn(60) }), now)).toBe(
			'Hibernates in 1 h if idle'
		);
		expect(idleWarning(machine({ idle_stop_at: stopIn(61) }), now)).toBeNull();
		expect(idleWarning(machine({ idle_stop_at: stopIn(-1) }), now)).toBe('Hibernates soon if idle');
		expect(idleWarning(machine({ idle_stop_at: stopIn(25) }), now, 'stop')).toBe(
			'Stops in 25 min if idle'
		);
		expect(idleWarning(machine({ idle_stop_at: stopIn(-1) }), now, 'stop')).toBe(
			'Stops soon if idle'
		);
		expect(idleWarning(machine({ idle_stop_at: null }), now)).toBeNull();
	});

	it('detail row', () => {
		expect(idleDetail(machine({ idle_stop_at: stopIn(200) }), on, now)).toBe(
			'After 4 h without use'
		);
		expect(idleDetail(machine({ idle_stop_at: stopIn(25) }), on, now)).toBe(
			'In 25 min, if still idle'
		);
		expect(idleDetail(machine({ keep_running: true }), on, now)).toBe('Never (Keep running is on)');
		expect(idleDetail(machine(), { ...on, idle_stop_hours: 0 }, now)).toBe(
			'Never (off for everyone)'
		);
		expect(idleDetail(machine({ imported: true }), on, now)).toBe('Never (imported)');
	});
});

describe('idle-stopped status wording', () => {
	it('says a machine was stopped for being idle, only while it is stopped', () => {
		expect(stoppedText(machine({ state: 'stopped', idle_stopped_hours: 4 }))).toBe(
			'Stopped after 4 h idle.'
		);
		expect(stoppedText(machine({ state: 'stopped', idle_stopped_hours: null }))).toBe('Stopped.');
		expect(stoppedText(machine({ state: 'hibernated', idle_stopped_hours: 4 }))).toBe(
			'Hibernated after 4 h idle.'
		);
		expect(stoppedText(machine({ state: 'hibernated', idle_stopped_hours: null }))).toBe(
			'Hibernated.'
		);
		expect(stoppedText(machine({ state: 'running', idle_stopped_hours: 4 }))).toBe('Stopped.');
	});
	it('takes 1 to 365 whole days for automatic deletion, like labd', () => {
		expect(expiryDaysProblem(1)).toBe('');
		expect(expiryDaysProblem(365)).toBe('');
		for (const d of [0, 366, 2.5, NaN, -1]) expect(expiryDaysProblem(d)).toMatch(/from 1 to 365/);
	});
});
