import { describe, expect, it } from 'vitest';
import { LabApiError } from '#lib/api/client.js';
import {
	consoleProblem,
	keysymFor,
	MAX_RECONNECTS,
	reconnectDelay,
	shouldRetry,
	textToKeyEvents,
	textToKeysyms
} from './rules.js';

describe('reconnecting', () => {
	it('backs off 1, 2, 4 s and stops after the last try', () => {
		expect([1, 2, 3].map(reconnectDelay)).toEqual([1000, 2000, 4000]);
		expect(reconnectDelay(MAX_RECONNECTS)).not.toBeNull();
		expect(reconnectDelay(MAX_RECONNECTS + 1)).toBeNull();
		expect(reconnectDelay(0)).toBeNull();
	});
	it('retries guacd’s 515 and plain drops, not client errors or a user disconnect', () => {
		expect(shouldRetry(515, false)).toBe(true);
		expect(shouldRetry(null, false)).toBe(true);
		expect(shouldRetry(0x0301, false)).toBe(false);
		expect(shouldRetry(515, true)).toBe(false);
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
