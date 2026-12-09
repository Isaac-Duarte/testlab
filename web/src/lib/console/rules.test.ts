import { describe, expect, it } from 'vitest';
import { LabApiError } from '#lib/api/client.js';
import {
	BOOT_RECONNECT_DELAYS_MS,
	closeReason,
	consoleProblem,
	formatIdleDuration,
	formatIdleMessage,
	GUAC_STATUS,
	isBootRetryCode,
	isIdleDisconnect,
	keysymFor,
	MAX_BOOT_RECONNECTS,
	MAX_RECONNECTS,
	maxReconnects,
	reconnectDelay,
	shouldRetry,
	textToKeyEvents,
	textToKeysyms
} from './rules.js';

describe('reconnecting', () => {
	it('backs off 1, 2, 4 s and stops after the last try for plain drops and 519', () => {
		expect([1, 2, 3].map((a) => reconnectDelay(a))).toEqual([1000, 2000, 4000]);
		expect([1, 2, 3].map((a) => reconnectDelay(a, GUAC_STATUS.UPSTREAM_NOT_FOUND))).toEqual([
			1000, 2000, 4000
		]);
		expect(reconnectDelay(MAX_RECONNECTS)).not.toBeNull();
		expect(reconnectDelay(MAX_RECONNECTS + 1)).toBeNull();
		expect(reconnectDelay(0)).toBeNull();
		expect(maxReconnects(GUAC_STATUS.UPSTREAM_NOT_FOUND)).toBe(5);
	});
	it('uses gentle capped backoff (2s, 3s, 5s, 12 tries) for boot/upstream-not-ready codes', () => {
		for (const code of [
			GUAC_STATUS.UPSTREAM_ERROR,
			GUAC_STATUS.UPSTREAM_TIMEOUT,
			GUAC_STATUS.SERVER_ERROR,
			GUAC_STATUS.SERVER_BUSY,
			GUAC_STATUS.UPSTREAM_UNAVAILABLE
		]) {
			expect(isBootRetryCode(code)).toBe(true);
			expect(maxReconnects(code)).toBe(MAX_BOOT_RECONNECTS);
			expect([1, 2, 3, 4, 12].map((a) => reconnectDelay(a, code))).toEqual([
				2000, 3000, 5000, 5000, 5000
			]);
			expect(reconnectDelay(MAX_BOOT_RECONNECTS + 1, code)).toBeNull();
		}
		const totalMs = BOOT_RECONNECT_DELAYS_MS.reduce((a, b) => a + b, 0);
		expect(totalMs).toBeGreaterThanOrEqual(50_000);
		expect(totalMs).toBeLessThanOrEqual(65_000);
	});
	it('retries guacd’s 515/514/512/519 and plain drops, never inactivity/conflict/client/user close', () => {
		expect(shouldRetry(515, false)).toBe(true);
		expect(shouldRetry(514, false)).toBe(true);
		expect(shouldRetry(512, false)).toBe(true);
		expect(shouldRetry(519, false)).toBe(true);
		expect(shouldRetry(null, false)).toBe(true);
		expect(shouldRetry(GUAC_STATUS.SESSION_TIMEOUT, false)).toBe(false);
		expect(shouldRetry(GUAC_STATUS.SESSION_CONFLICT, false)).toBe(false);
		expect(shouldRetry(GUAC_STATUS.SESSION_CLOSED, false)).toBe(false);
		expect(shouldRetry(GUAC_STATUS.RESOURCE_NOT_FOUND, false)).toBe(false);
		expect(shouldRetry(0x0301, false)).toBe(false);
		expect(shouldRetry(0x0308, false)).toBe(false);
		expect(shouldRetry(515, true)).toBe(false);
		expect(shouldRetry(515, false, 'idle_timeout')).toBe(false);
		expect(shouldRetry(null, false, 'Disconnected after 30 minutes of inactivity.')).toBe(false);
	});
	it('detects and formats inactivity disconnects cleanly', () => {
		expect(isIdleDisconnect(GUAC_STATUS.SESSION_TIMEOUT)).toBe(true);
		expect(isIdleDisconnect(null, 'idle_timeout')).toBe(true);
		expect(isIdleDisconnect(515, null)).toBe(false);
		expect(formatIdleMessage('Disconnected after 30 minutes of inactivity.')).toBe(
			'Disconnected after 30 minutes of inactivity'
		);
		expect(formatIdleMessage('522')).toBe('Disconnected due to inactivity');
		expect(formatIdleMessage('idle_timeout')).toBe('Disconnected due to inactivity');
		expect(formatIdleDuration(30 * 60 * 1000)).toBe('Disconnected after 30 minutes of inactivity');
		expect(formatIdleDuration(60 * 60 * 1000)).toBe('Disconnected after 1 hour of inactivity');
		expect(formatIdleDuration(45 * 1000)).toBe('Disconnected after 45 seconds of inactivity');
		expect(
			closeReason(GUAC_STATUS.SESSION_TIMEOUT, 'Disconnected after 30 minutes of inactivity.')
		).toBe('Disconnected after 30 minutes of inactivity.');
	});
});

describe('consoleProblem', () => {
	it('409: not running, offers to start it', () => {
		const p = consoleProblem(
			new LabApiError(409, {
				code: 'conflict',
				message: 'the machine isn’t running',
				hint: 'wait until it has started'
			}),
			'win11'
		);
		expect(p).toMatchObject({
			title: 'win11 isn’t running',
			hint: 'Wait until it has started.',
			canStart: true,
			retryable: true
		});
	});
	it('409: doesn’t repeat labd’s “isn’t running” under the title', () => {
		const p = consoleProblem(
			new LabApiError(409, {
				code: 'conflict',
				message: "max-stopped isn't running",
				hint: 'Start it first.'
			}),
			'max-stopped'
		);
		expect(p).toMatchObject({
			title: 'max-stopped isn’t running',
			detail: '',
			hint: 'Start it first.'
		});
	});
	it('422 unsupported: says so plainly with the server’s hint, no retry', () => {
		const p = consoleProblem(
			new LabApiError(422, {
				code: 'unsupported',
				message: 'this machine only has a SPICE display',
				hint: 'switch its display to VNC'
			}),
			'win11'
		);
		expect(p).toMatchObject({
			title: 'win11’s display type isn’t supported in the browser',
			hint: 'Switch its display to VNC.',
			retryable: false,
			canStart: false
		});
	});
	it('403 keeps the server’s message (it names the owner)', () => {
		const p = consoleProblem(
			new LabApiError(403, {
				code: 'forbidden',
				message: 'only Dana Kim or an admin can open this machine',
				hint: null
			}),
			'win11'
		);
		expect(p.title).toBe('You can’t open win11');
		expect(p.detail).toContain('Dana Kim');
	});
});

describe('typing text as keystrokes', () => {
	it('maps Latin-1, newlines and other characters to X11 keysyms', () => {
		expect(keysymFor('a')).toBe(0x61);
		expect(keysymFor('é')).toBe(0xe9);
		expect(keysymFor('\n')).toBe(0xff0d);
		expect(keysymFor('€')).toBe(0x010020ac);
		expect(textToKeysyms('a\r\nb')).toEqual([0x61, 0xff0d, 0x62]);
	});
	it('holds Shift for shifted characters (QEMU’s VNC server doesn’t add it: `_` arrived as `-`)', () => {
		const SHIFT = 0xffe1;
		expect(textToKeyEvents('a_')).toEqual([
			[1, 0x61],
			[0, 0x61],
			[1, SHIFT],
			[1, 0x5f],
			[0, 0x5f],
			[0, SHIFT]
		]);
		expect(textToKeyEvents('A')).toEqual([
			[1, SHIFT],
			[1, 0x41],
			[0, 0x41],
			[0, SHIFT]
		]);
		expect(textToKeyEvents('-\n')).toEqual([
			[1, 0x2d],
			[0, 0x2d],
			[1, 0xff0d],
			[0, 0xff0d]
		]);
	});
});
