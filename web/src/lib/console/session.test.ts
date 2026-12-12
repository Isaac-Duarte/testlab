import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { GUAC_STATUS, MAX_BOOT_RECONNECTS } from './rules.js';

type FakeClient = {
	onstatechange: ((state: number) => void) | null;
	onerror: ((status: { code: number; message?: string }) => void) | null;
	connect: ReturnType<typeof vi.fn>;
	disconnect: ReturnType<typeof vi.fn>;
	sendMouseState: ReturnType<typeof vi.fn>;
	sendKeyEvent: ReturnType<typeof vi.fn>;
	sendSize: ReturnType<typeof vi.fn>;
	getDisplay: () => {
		getElement: () => FakeEl;
		getWidth: () => number;
		getHeight: () => number;
		scale: ReturnType<typeof vi.fn>;
		onresize: (() => void) | null;
	};
};

type FakeTunnel = {
	onerror: ((status: { code: number; message?: string }) => void) | null;
	onstatechange: ((state: number) => void) | null;
};

type FakeKeyboard = {
	onkeydown: ((k: number) => boolean) | null;
	onkeyup: ((k: number) => void) | null;
	reset: ReturnType<typeof vi.fn>;
};

type FakeMouse = {
	handlers: ((e: { state: unknown }) => void)[];
	onEach: (_names: string[], fn: (e: { state: unknown }) => void) => void;
};

type FakeEl = {
	clientWidth: number;
	clientHeight: number;
	appendChild: ReturnType<typeof vi.fn>;
	remove: ReturnType<typeof vi.fn>;
	focus: ReturnType<typeof vi.fn>;
	addEventListener: ReturnType<typeof vi.fn>;
};

const mocks = vi.hoisted(() => ({
	openConsole: vi.fn(),
	clients: [] as FakeClient[],
	tunnels: [] as FakeTunnel[],
	keyboards: [] as FakeKeyboard[],
	mice: [] as FakeMouse[]
}));

vi.mock('#lib/api/client.js', async (importOriginal) => {
	const actual = await importOriginal<typeof import('#lib/api/client.js')>();
	return {
		...actual,
		api: {
			...actual.api,
			openConsole: mocks.openConsole
		}
	};
});

vi.mock('./guacamole.js', () => {
	function makeEl(): FakeEl {
		return {
			clientWidth: 1280,
			clientHeight: 800,
			appendChild: vi.fn(),
			remove: vi.fn(),
			focus: vi.fn(),
			addEventListener: vi.fn()
		};
	}
	class WebSocketTunnel {
		onerror: FakeTunnel['onerror'] = null;
		onstatechange: FakeTunnel['onstatechange'] = null;
		constructor() {
			mocks.tunnels.push(this);
		}
	}
	class Client {
		onstatechange: FakeClient['onstatechange'] = null;
		onerror: FakeClient['onerror'] = null;
		connect = vi.fn();
		disconnect = vi.fn();
		sendMouseState = vi.fn();
		sendKeyEvent = vi.fn();
		sendSize = vi.fn();
		#display = {
			getElement: () => makeEl(),
			getWidth: () => 1280,
			getHeight: () => 800,
			scale: vi.fn(),
			onresize: null as (() => void) | null
		};
		constructor() {
			mocks.clients.push(this);
		}
		getDisplay() {
			return this.#display;
		}
	}
	class Mouse {
		handlers: FakeMouse['handlers'] = [];
		constructor() {
			mocks.mice.push(this);
		}
		onEach(_names: string[], fn: (e: { state: unknown }) => void) {
			this.handlers.push(fn);
		}
	}
	class Keyboard {
		onkeydown: FakeKeyboard['onkeydown'] = null;
		onkeyup: FakeKeyboard['onkeyup'] = null;
		reset = vi.fn();
		constructor() {
			mocks.keyboards.push(this);
		}
	}
	return {
		default: { WebSocketTunnel, Client, Mouse, Keyboard },
		KEYSYM: { ControlLeft: 0xffe3, AltLeft: 0xffe9, Delete: 0xffff }
	};
});

import { LabApiError } from '#lib/api/client.js';
import { ConsoleSession } from './session.svelte.js';

function makeHost(): HTMLElement {
	return {
		clientWidth: 1280,
		clientHeight: 800,
		appendChild: vi.fn(),
		remove: vi.fn(),
		focus: vi.fn(),
		addEventListener: vi.fn()
	} as unknown as HTMLElement;
}

async function flush() {
	await Promise.resolve();
	await Promise.resolve();
}

describe('ConsoleSession', () => {
	beforeEach(() => {
		vi.useFakeTimers();
		mocks.openConsole.mockReset();
		mocks.clients.length = 0;
		mocks.tunnels.length = 0;
		mocks.keyboards.length = 0;
		mocks.mice.length = 0;
		vi.stubGlobal('window', {
			devicePixelRatio: 1,
			addEventListener: vi.fn(),
			removeEventListener: vi.fn()
		});
		mocks.openConsole.mockResolvedValue({
			token: 'tok',
			protocol: 'rdp',
			ws_url: '/api/console/ws',
			expires_in_secs: 60
		});
	});

	afterEach(() => {
		vi.unstubAllGlobals();
		vi.useRealTimers();
	});

	it('retries Guacamole 515 with capped backoff up to 12 attempts, then gives up', async () => {
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();
		expect(mocks.openConsole).toHaveBeenCalledTimes(1);

		// First failure (515) schedules attempt 1 after 2000ms in boot-wait mode.
		const failLast = () => {
			const c = mocks.clients.at(-1)!;
			c.onerror?.({ code: GUAC_STATUS.UPSTREAM_ERROR });
			c.onstatechange?.(5);
		};

		failLast();
		expect(s.phase).toBe('reconnecting');
		expect(s.waitingForBoot).toBe(true);
		expect(s.attempt).toBe(1);
		expect(s.maxAttempts).toBe(MAX_BOOT_RECONNECTS);

		// Not yet retried at 1999ms, retries at 2000ms.
		await vi.advanceTimersByTimeAsync(1999);
		expect(mocks.openConsole).toHaveBeenCalledTimes(1);
		await vi.advanceTimersByTimeAsync(1);
		expect(mocks.openConsole).toHaveBeenCalledTimes(2);

		// Second failure waits 3000ms.
		failLast();
		expect(s.attempt).toBe(2);
		await vi.advanceTimersByTimeAsync(2999);
		expect(mocks.openConsole).toHaveBeenCalledTimes(2);
		await vi.advanceTimersByTimeAsync(1);
		expect(mocks.openConsole).toHaveBeenCalledTimes(3);

		// Remaining 10 attempts wait 5000ms each.
		for (let attempt = 3; attempt <= MAX_BOOT_RECONNECTS; attempt++) {
			failLast();
			expect(s.attempt).toBe(attempt);
			await vi.advanceTimersByTimeAsync(5000);
		}
		expect(mocks.openConsole).toHaveBeenCalledTimes(MAX_BOOT_RECONNECTS + 1);

		// Final failure gives up cleanly.
		failLast();
		expect(s.phase).toBe('lost');
		expect(s.lostReason).toContain(`Gave up after ${MAX_BOOT_RECONNECTS} reconnect attempts.`);
		stop();
	});

	it('supports Retry now, Cancel, and stopping immediately when the machine stops', async () => {
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();

		const c1 = mocks.clients.at(-1)!;
		c1.onerror?.({ code: GUAC_STATUS.UPSTREAM_ERROR });
		c1.onstatechange?.(5);
		expect(s.phase).toBe('reconnecting');

		// Retry now fires immediately without waiting 2000ms.
		s.retryNow();
		await flush();
		expect(mocks.openConsole).toHaveBeenCalledTimes(2);

		// Fail again, then machine stops -> retries halt immediately.
		const c2 = mocks.clients.at(-1)!;
		c2.onerror?.({ code: GUAC_STATUS.UPSTREAM_ERROR });
		c2.onstatechange?.(5);
		expect(s.phase).toBe('reconnecting');

		s.stopForMachineState('stopped');
		expect(s.phase).toBe('failed');
		expect(s.problem?.canStart).toBe(true);
		await vi.advanceTimersByTimeAsync(30_000);
		expect(mocks.openConsole).toHaveBeenCalledTimes(2);

		// Reconnect, fail with 515, then user clicks Cancel/Disconnect -> no further retries.
		s.reconnect();
		await flush();
		expect(mocks.openConsole).toHaveBeenCalledTimes(3);
		const c3 = mocks.clients.at(-1)!;
		c3.onerror?.({ code: GUAC_STATUS.UPSTREAM_ERROR });
		c3.onstatechange?.(5);
		expect(s.phase).toBe('reconnecting');

		s.disconnect();
		expect(s.phase).toBe('closed');
		await vi.advanceTimersByTimeAsync(30_000);
		expect(mocks.openConsole).toHaveBeenCalledTimes(3);
		stop();
	});

	it('stops retrying and enables Resume when the machine enters hibernated', async () => {
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();

		const c = mocks.clients.at(-1)!;
		c.onerror?.({ code: GUAC_STATUS.UPSTREAM_ERROR });
		c.onstatechange?.(5);
		expect(s.phase).toBe('reconnecting');

		s.stopForMachineState('hibernated');
		expect(s.phase).toBe('failed');
		expect(s.problem?.title).toBe('win11 is hibernated');
		expect(s.problem?.hint).toContain('Resume');
		expect(s.problem?.canStart).toBe(true);
		expect(s.problem?.retryable).toBe(true);
		await vi.advanceTimersByTimeAsync(30_000);
		expect(mocks.openConsole).toHaveBeenCalledTimes(1);
		stop();
	});

	it('transitions to idle without auto-reconnecting on backend inactivity timeout (522)', async () => {
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();

		const c = mocks.clients.at(-1)!;
		c.onstatechange?.(3); // connected
		expect(s.phase).toBe('connected');

		c.onerror?.({
			code: GUAC_STATUS.SESSION_TIMEOUT,
			message: 'Disconnected after 30 minutes of inactivity.'
		});
		c.onstatechange?.(5); // disconnected

		expect(s.phase).toBe('idle');
		expect(s.idleMessage).toBe('Disconnected after 30 minutes of inactivity');

		// Must NEVER auto-reconnect.
		await vi.advanceTimersByTimeAsync(120_000);
		expect(mocks.openConsole).toHaveBeenCalledTimes(1);
		expect(s.phase).toBe('idle');
		stop();
	});

	it('local inactivity guard resets on input and disconnects to idle without reconnecting', async () => {
		const s = new ConsoleSession('m1', 'win11', undefined, 5000);
		const stop = s.mount(makeHost());
		await flush();

		const c = mocks.clients.at(-1)!;
		c.onstatechange?.(3); // connected
		expect(s.phase).toBe('connected');

		// User input at 3s resets the 5s local timer.
		await vi.advanceTimersByTimeAsync(3000);
		expect(s.phase).toBe('connected');
		mocks.keyboards.at(-1)!.onkeydown?.(0x61);
		await vi.advanceTimersByTimeAsync(3000);
		expect(s.phase).toBe('connected');

		// Quiet for 5s -> transitions to idle, never reconnects.
		await vi.advanceTimersByTimeAsync(2000);
		expect(s.phase).toBe('idle');
		expect(s.idleMessage).toBe('Disconnected after 5 seconds of inactivity');

		await vi.advanceTimersByTimeAsync(60_000);
		expect(mocks.openConsole).toHaveBeenCalledTimes(1);
		expect(s.phase).toBe('idle');
		stop();
	});

	it('read-only watch mode sends read_only=true and suppresses input listeners', async () => {
		mocks.openConsole.mockResolvedValue({
			token: 'tok-watch',
			protocol: 'vnc',
			ws_url: '/api/console/ws',
			expires_in_secs: 60,
			read_only: true,
			recording: false,
			joined: true
		});
		const s = new ConsoleSession('m1', 'win11', undefined, undefined, { readOnly: true });
		const stop = s.mount(makeHost());
		await flush();

		expect(mocks.openConsole).toHaveBeenCalledWith(
			'm1',
			expect.objectContaining({ read_only: true })
		);
		expect(s.readOnly).toBe(true);
		expect(s.joined).toBe(true);
		expect(mocks.keyboards).toHaveLength(0);
		expect(mocks.mice).toHaveLength(0);
		s.ctrlAltDel();
		s.typeText('abc');
		expect(mocks.clients.at(-1)!.sendKeyEvent).not.toHaveBeenCalled();
		stop();
	});

	it('toggleRecording reconnects with record=true and updates recordingId', async () => {
		mocks.openConsole
			.mockResolvedValueOnce({
				token: 'tok-1',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: false,
				recording: false,
				joined: false
			})
			.mockResolvedValueOnce({
				token: 'tok-2',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: false,
				recording: true,
				recording_id: 'rec-123',
				joined: false
			});
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();
		expect(s.record).toBe(false);
		expect(s.recordingId).toBeNull();

		s.toggleRecording();
		await flush();
		expect(mocks.openConsole).toHaveBeenLastCalledWith(
			'm1',
			expect.objectContaining({ record: true })
		);
		expect(s.record).toBe(true);
		expect(s.recordingId).toBe('rec-123');
		stop();
	});

	it('uses custom opener and retries 409 conflict while retryConflict is enabled', async () => {
		const opener = vi
			.fn()
			.mockRejectedValueOnce(
				new LabApiError(409, {
					code: 'conflict',
					message: 'The build machine hasn’t started yet',
					hint: null
				})
			)
			.mockResolvedValueOnce({
				token: 'tok-build',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: true,
				recording: false,
				joined: false
			});

		const s = new ConsoleSession('job-1', 'Windows 11 base image', undefined, undefined, {
			readOnly: true,
			opener,
			retryConflict: true
		});
		const stop = s.mount(makeHost());
		await flush();

		expect(mocks.openConsole).not.toHaveBeenCalled();
		expect(opener).toHaveBeenCalledTimes(1);
		expect(opener).toHaveBeenCalledWith(expect.objectContaining({ read_only: true }));
		expect(s.phase).toBe('reconnecting');
		expect(s.waitingForBoot).toBe(true);
		expect(s.attempt).toBe(1);
		expect(s.maxAttempts).toBe(MAX_BOOT_RECONNECTS);
		expect(s.conflictMessage).toBe('The build machine hasn’t started yet');

		await vi.advanceTimersByTimeAsync(2000);
		await flush();
		expect(opener).toHaveBeenCalledTimes(2);
		expect(s.conflictMessage).toBe('');

		mocks.clients.at(-1)!.onstatechange?.(3);
		expect(s.phase).toBe('connected');
		expect(s.waitingForBoot).toBe(false);
		stop();
	});

	it('setReadOnly toggles readOnly, reconnects, and wires input listeners only when interactive', async () => {
		const opener = vi
			.fn()
			.mockResolvedValueOnce({
				token: 'tok-ro',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: true,
				recording: false,
				joined: false
			})
			.mockResolvedValueOnce({
				token: 'tok-rw',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: false,
				recording: false,
				joined: false
			})
			.mockResolvedValueOnce({
				token: 'tok-ro-2',
				protocol: 'vnc',
				ws_url: '/api/console/ws',
				expires_in_secs: 60,
				read_only: true,
				recording: false,
				joined: false
			});

		const s = new ConsoleSession('job-1', 'Windows 11 base image', undefined, undefined, {
			readOnly: true,
			opener
		});
		const stop = s.mount(makeHost());
		await flush();

		expect(s.readOnly).toBe(true);
		expect(mocks.keyboards).toHaveLength(0);
		expect(mocks.mice).toHaveLength(0);

		// Calling with same value is a no-op.
		s.setReadOnly(true);
		expect(opener).toHaveBeenCalledTimes(1);

		// Enable interactive mode.
		s.setReadOnly(false);
		await flush();
		expect(s.readOnly).toBe(false);
		expect(opener).toHaveBeenCalledTimes(2);
		expect(opener.mock.calls[1]?.[0]).not.toHaveProperty('read_only');
		expect(mocks.keyboards).toHaveLength(1);
		expect(mocks.mice).toHaveLength(1);

		// Switch back to read-only.
		s.setReadOnly(true);
		await flush();
		expect(s.readOnly).toBe(true);
		expect(opener).toHaveBeenCalledTimes(3);
		expect(opener.mock.calls[2]?.[0]).toMatchObject({ read_only: true });
		expect(mocks.keyboards).toHaveLength(1);
		stop();
	});

	it('stopForBuildEnded cancels retries and shows non-retryable ended state', async () => {
		const opener = vi.fn().mockRejectedValue(
			new LabApiError(409, {
				code: 'conflict',
				message: 'The build machine hasn’t started yet',
				hint: null
			})
		);
		const s = new ConsoleSession('job-1', 'Windows 11 base image', undefined, undefined, {
			readOnly: true,
			opener,
			retryConflict: true
		});
		const stop = s.mount(makeHost());
		await flush();
		expect(s.phase).toBe('reconnecting');

		s.stopForBuildEnded('Base image build finished', 'The base image is ready on Images.');
		expect(s.phase).toBe('failed');
		expect(s.waitingForBoot).toBe(false);
		expect(s.attempt).toBe(0);
		expect(s.problem).toMatchObject({
			title: 'Base image build finished',
			hint: 'The base image is ready on Images.',
			retryable: false,
			canStart: false
		});

		// Must not retry after stopForBuildEnded.
		await vi.advanceTimersByTimeAsync(30_000);
		expect(opener).toHaveBeenCalledTimes(1);
		stop();
	});

	it('ignores stale in-flight open() responses when setReadOnly, disconnect, or stopForBuildEnded races them', async () => {
		type Deferred = {
			resolve: (v: {
				token: string;
				protocol: 'vnc';
				ws_url: string;
				expires_in_secs: number;
				read_only: boolean;
				recording: boolean;
				joined: boolean;
			}) => void;
			reject: (e: unknown) => void;
		};
		const pending: Deferred[] = [];
		const opener = vi.fn(
			() =>
				new Promise<Parameters<Deferred['resolve']>[0]>((resolve, reject) => {
					pending.push({ resolve, reject });
				})
		);

		const appendChild = vi.fn();
		const host = { ...makeHost(), appendChild } as unknown as HTMLElement;
		const s = new ConsoleSession('job-1', 'Windows 11 base image', undefined, undefined, {
			readOnly: true,
			opener,
			retryConflict: true
		});
		const stop = s.mount(host);
		expect(pending).toHaveLength(1);

		// Toggle readOnly while the first request is still in-flight.
		s.setReadOnly(false);
		expect(pending).toHaveLength(2);

		// Second request resolves first; then stale first request resolves later.
		pending[1]!.resolve({
			token: 'tok-new',
			protocol: 'vnc',
			ws_url: '/api/console/ws',
			expires_in_secs: 60,
			read_only: false,
			recording: false,
			joined: false
		});
		await flush();
		expect(mocks.clients).toHaveLength(1);
		expect(mocks.clients[0]!.connect).toHaveBeenCalledWith('token=tok-new');

		pending[0]!.resolve({
			token: 'tok-stale',
			protocol: 'vnc',
			ws_url: '/api/console/ws',
			expires_in_secs: 60,
			read_only: true,
			recording: false,
			joined: false
		});
		await flush();
		// Stale resolution must not create a second client or duplicate display element.
		expect(mocks.clients).toHaveLength(1);
		expect(appendChild).toHaveBeenCalledTimes(1);

		// Now reconnect and call stopForBuildEnded while the 3rd request is in-flight.
		s.reconnect();
		expect(pending).toHaveLength(3);
		s.stopForBuildEnded('Base image build finished', 'Ready on Images.');
		expect(s.phase).toBe('failed');

		// Even if that in-flight request rejects with 409, it must NOT start a retry timer.
		pending[2]!.reject(
			new LabApiError(409, {
				code: 'conflict',
				message: 'The build machine hasn’t started yet',
				hint: null
			})
		);
		await flush();
		expect(s.phase).toBe('failed');
		expect(s.problem?.title).toBe('Base image build finished');
		await vi.advanceTimersByTimeAsync(30_000);
		expect(opener).toHaveBeenCalledTimes(3);

		// And disconnect() while a 4th request is in-flight must ignore its later resolution.
		s.reconnect();
		expect(pending).toHaveLength(4);
		s.disconnect();
		expect(s.phase).toBe('closed');
		pending[3]!.resolve({
			token: 'tok-after-disconnect',
			protocol: 'vnc',
			ws_url: '/api/console/ws',
			expires_in_secs: 60,
			read_only: false,
			recording: false,
			joined: false
		});
		await flush();
		expect(s.phase).toBe('closed');
		expect(mocks.clients).toHaveLength(1);
		stop();
	});

	it('constructs Guacamole.Keyboard once per mount across reconnect, toggleRecording, and setReadOnly cycles', async () => {
		const s = new ConsoleSession('m1', 'win11');
		const stop = s.mount(makeHost());
		await flush();
		expect(mocks.keyboards).toHaveLength(1);
		const kb = mocks.keyboards[0]!;
		expect(kb.onkeydown).toBeTypeOf('function');

		// Reconnect reuses the same keyboard and binds it to the new client.
		s.reconnect();
		await flush();
		expect(mocks.keyboards).toHaveLength(1);
		expect(kb.reset).toHaveBeenCalled();
		kb.onkeydown?.(0x61);
		expect(mocks.clients[0]!.sendKeyEvent).not.toHaveBeenCalled();
		expect(mocks.clients[1]!.sendKeyEvent).toHaveBeenCalledWith(1, 0x61);

		// toggleRecording reuses the same keyboard.
		s.toggleRecording();
		await flush();
		expect(mocks.keyboards).toHaveLength(1);

		// Switching to read-only clears handlers and resets without constructing another keyboard.
		s.setReadOnly(true);
		await flush();
		expect(mocks.keyboards).toHaveLength(1);
		expect(kb.onkeydown).toBeNull();
		expect(kb.onkeyup).toBeNull();

		// Switching back to interactive re-attaches handlers on the same single keyboard instance.
		s.setReadOnly(false);
		await flush();
		expect(mocks.keyboards).toHaveLength(1);
		expect(kb.onkeydown).toBeTypeOf('function');
		kb.onkeyup?.(0x61);
		expect(mocks.clients.at(-1)!.sendKeyEvent).toHaveBeenCalledWith(0, 0x61);

		stop();
		expect(kb.onkeydown).toBeNull();
		expect(kb.onkeyup).toBeNull();
	});
});
