// One browser console session: asks labd for a single-use token, opens the Guacamole
// tunnel, and reconnects by itself (with a fresh token, backing off) when guacd drops
// or while a booting machine's desktop isn't ready yet. Never auto-reconnects after an
// inactivity disconnect.
import { api, LabApiError } from '#lib/api/client.js';
import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
import type { MachineState } from '#lib/api/types/MachineState.js';
import type { OpenConsoleRequest } from '#lib/api/types/OpenConsoleRequest.js';
import type { OpenConsoleResponse } from '#lib/api/types/OpenConsoleResponse.js';
import Guacamole, { KEYSYM, type Client, type Mouse } from './guacamole.js';
import {
	closeReason,
	consoleProblem,
	formatIdleDuration,
	formatIdleMessage,
	GUAC_STATUS,
	isBootRetryCode,
	isIdleDisconnect,
	MAX_RECONNECTS,
	maxReconnects,
	reconnectDelay,
	shouldRetry,
	textToKeyEvents,
	type ConsoleProblem
} from './rules.js';

export interface ConsoleSessionOptions {
	readOnly?: boolean;
	record?: boolean;
	/** Custom console-opening call (defaults to `api.openConsole(machineId, req)`). */
	opener?: (req: OpenConsoleRequest) => Promise<OpenConsoleResponse>;
	/**
	 * When true (or returning true), HTTP 409 Conflict from the opener is retried using the
	 * boot-wait backoff instead of failing immediately (e.g. while a build or creating VM boots).
	 */
	retryConflict?: boolean | (() => boolean);
}

export type ConsolePhase =
	| 'requesting'
	| 'connecting'
	| 'connected'
	| 'reconnecting'
	| 'idle'
	| 'lost'
	| 'failed'
	| 'closed';

const GUAC_DISCONNECTED = 5;
const GUAC_CONNECTED = 3;
const GUAC_TUNNEL_CLOSED = 2;

export class ConsoleSession {
	phase = $state<ConsolePhase>('requesting');
	protocol = $state<ConsoleProtocol | null>(null);
	problem = $state<ConsoleProblem | null>(null);
	/** Why it closed, in plain words, when the retries ran out or a non-retryable error occurred. */
	lostReason = $state('');
	/** Friendly heading shown when disconnected for inactivity. */
	idleMessage = $state('');
	attempt = $state(0);
	maxAttempts = $state<number>(MAX_RECONNECTS);
	/** True while waiting on initial boot/startup (e.g. guacd 515 before first connect). */
	waitingForBoot = $state(false);
	/** Fit the remote screen to the window (true) or show it 1:1 (false). */
	fit = $state(true);
	/** Read-only watch mode: keyboard/mouse input is disabled and `read_only=true` is requested. */
	readOnly = $state(false);
	/** Whether this session requests server-side `.guac` recording. */
	record = $state(false);
	/** Recording UUID returned by labd when `record` is active. */
	recordingId = $state<string | null>(null);
	/** True when this read-only viewer joined an already-active console session. */
	joined = $state(false);
	/** Server's 409 message while retrying in boot-wait mode (empty when not waiting on 409). */
	conflictMessage = $state('');

	#client: Client | null = null;
	#tunnel: InstanceType<typeof Guacamole.WebSocketTunnel> | null = null;
	#keyboard: InstanceType<typeof Guacamole.Keyboard> | null = null;
	#host: HTMLElement | null = null;
	#userClosed = false;
	#lastCode: number | null = null;
	#lastMessage: string | null = null;
	#timer: ReturnType<typeof setTimeout> | undefined;
	#idleTimer: ReturnType<typeof setTimeout> | undefined;
	#disposed = false;
	#ever = false;
	#openSeq = 0;
	#opener: ((req: OpenConsoleRequest) => Promise<OpenConsoleResponse>) | undefined;
	#retryConflict: boolean | (() => boolean) = false;

	constructor(
		private machineId: string,
		private machineName: string,
		private requested?: ConsoleProtocol,
		private idleTimeoutMs?: number,
		opts?: ConsoleSessionOptions
	) {
		this.readOnly = !!opts?.readOnly;
		this.record = !!opts?.record;
		this.#opener = opts?.opener;
		this.#retryConflict = opts?.retryConflict ?? false;
	}

	get live() {
		return this.phase === 'connected';
	}

	/** Attach to the box the screen goes in, and connect. */
	mount(host: HTMLElement) {
		this.#host = host;
		window.addEventListener('resize', this.#onResize);
		void this.#open();
		return () => this.dispose();
	}

	dispose() {
		this.#disposed = true;
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		window.removeEventListener('resize', this.#onResize);
		this.#teardown(true);
		this.#keyboard = null;
		this.#host = null;
	}

	disconnect() {
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		this.attempt = 0;
		this.waitingForBoot = false;
		this.conflictMessage = '';
		this.#teardown(true);
		this.phase = 'closed';
	}

	reconnect() {
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		this.attempt = 0;
		this.maxAttempts = MAX_RECONNECTS;
		this.waitingForBoot = false;
		this.conflictMessage = '';
		this.problem = null;
		this.idleMessage = '';
		void this.#open();
	}

	/** Skip the current reconnect backoff wait and try connecting immediately. */
	retryNow() {
		if (this.#disposed) return;
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		void this.#open();
	}

	/** Stop background reconnect retries immediately if the machine stopped or is being deleted. */
	stopForMachineState(state: MachineState) {
		if (this.phase !== 'reconnecting') return;
		if (state === 'running' || state === 'starting' || state === 'creating') return;
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		this.#teardown(true);
		this.attempt = 0;
		this.waitingForBoot = false;
		if (state === 'deleting') {
			this.problem = {
				title: `${this.machineName} is being deleted`,
				detail: '',
				hint: 'Its console is no longer available.',
				code: 'conflict',
				status: 409,
				retryable: false,
				canStart: false
			};
		} else if (state === 'hibernated') {
			this.problem = {
				title: `${this.machineName} is hibernated`,
				detail: '',
				hint: 'Resume it to continue where you left off.',
				code: 'conflict',
				status: 409,
				retryable: true,
				canStart: true
			};
		} else {
			this.problem = {
				title: `${this.machineName} isn’t running`,
				detail: '',
				hint: state === 'stopped' ? 'Start it, then reopen the console.' : '',
				code: 'conflict',
				status: 409,
				retryable: state !== 'archived',
				canStart: state === 'stopped'
			};
		}
		this.phase = 'failed';
	}

	/** Stop any pending retry timer when the machine itself can no longer be loaded. */
	cancelRetry() {
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		this.attempt = 0;
		this.waitingForBoot = false;
		this.conflictMessage = '';
	}

	/** Stop connecting or retrying when a build job shuts down its VM or reaches a terminal state. */
	stopForBuildEnded(title: string, hint: string) {
		if (
			this.phase === 'failed' &&
			this.problem?.title === title &&
			this.problem?.hint === hint &&
			!this.problem.retryable
		) {
			return;
		}
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		this.#teardown(true);
		this.attempt = 0;
		this.waitingForBoot = false;
		this.conflictMessage = '';
		this.problem = {
			title,
			detail: '',
			hint,
			code: 'conflict',
			status: 409,
			retryable: false,
			canStart: false
		};
		this.phase = 'failed';
	}

	/** Switch between read-only watching and interactive control, reconnecting cleanly. */
	setReadOnly(readOnly: boolean) {
		if (this.readOnly === readOnly) return;
		this.readOnly = readOnly;
		this.reconnect();
	}

	ctrlAltDel() {
		if (this.readOnly) return;
		const c = this.#client;
		if (!c) return;
		this.#bumpLocalActivity();
		const keys = [KEYSYM.ControlLeft, KEYSYM.AltLeft, KEYSYM.Delete];
		for (const k of keys) c.sendKeyEvent(1, k);
		for (const k of [...keys].reverse()) c.sendKeyEvent(0, k);
		this.#host?.focus();
	}

	/** Types text into the machine as keystrokes (works without clipboard support in the guest). */
	typeText(text: string) {
		if (this.readOnly) return;
		const c = this.#client;
		if (!c) return;
		this.#bumpLocalActivity();
		for (const [pressed, k] of textToKeyEvents(text)) c.sendKeyEvent(pressed, k);
		this.#host?.focus();
	}

	/** Start or stop recording by reconnecting cleanly with the updated `record` setting. */
	toggleRecording() {
		this.record = !this.record;
		if (!this.record) this.recordingId = null;
		this.reconnect();
	}

	toggleFit() {
		this.fit = !this.fit;
		this.#scale();
	}

	focus() {
		this.#host?.focus();
	}

	#bumpLocalActivity() {
		const ms = this.idleTimeoutMs;
		if (!ms || ms <= 0 || this.phase !== 'connected' || this.#disposed) return;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = setTimeout(() => this.#disconnectIdle(formatIdleDuration(ms)), ms);
	}

	#disconnectIdle(heading: string) {
		this.#openSeq += 1;
		clearTimeout(this.#timer);
		this.#timer = undefined;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		this.#teardown(true);
		if (this.#disposed) return;
		this.idleMessage = heading;
		this.attempt = 0;
		this.waitingForBoot = false;
		this.phase = 'idle';
	}

	#size() {
		const el = this.#host!;
		const ratio = window.devicePixelRatio || 1;
		return {
			width: Math.min(8192, Math.max(1, Math.round(el.clientWidth * ratio))),
			height: Math.min(8192, Math.max(1, Math.round(el.clientHeight * ratio))),
			dpi: Math.min(480, Math.max(48, Math.round(96 * ratio)))
		};
	}

	#scale = () => {
		const c = this.#client;
		const el = this.#host;
		if (!c || !el) return;
		const d = c.getDisplay();
		if (!d.getWidth() || !d.getHeight()) return;
		const ratio = window.devicePixelRatio || 1;
		d.scale(
			this.fit
				? Math.min(el.clientWidth / d.getWidth(), el.clientHeight / d.getHeight())
				: 1 / ratio
		);
	};

	#onResize = () => {
		if (!this.#client || this.phase !== 'connected') return;
		if (!this.readOnly) {
			this.#bumpLocalActivity();
			const s = this.#size();
			this.#client.sendSize(s.width, s.height);
		}
		this.#scale();
	};

	#teardown(userClosed: boolean) {
		this.#userClosed = userClosed;
		clearTimeout(this.#idleTimer);
		this.#idleTimer = undefined;
		if (this.#keyboard) {
			this.#keyboard.reset();
			this.#keyboard.onkeydown = null;
			this.#keyboard.onkeyup = null;
		}
		const t = this.#tunnel;
		this.#tunnel = null;
		if (t) {
			t.onerror = null;
			t.onstatechange = null;
		}
		const c = this.#client;
		this.#client = null;
		if (c) {
			c.onstatechange = null;
			c.onerror = null;
			c.disconnect();
			c.getDisplay().getElement().remove();
		}
	}

	async #open() {
		if (this.#disposed || !this.#host) return;
		const seq = ++this.#openSeq;
		this.#teardown(true);
		this.#userClosed = false;
		this.#lastCode = null;
		this.#lastMessage = null;
		if (this.attempt === 0) this.phase = this.#ever ? 'connecting' : 'requesting';

		let res;
		try {
			// A fresh single-use token on every (re)connect.
			const req: OpenConsoleRequest = {
				...this.#size(),
				timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
				...(this.requested ? { protocol: this.requested } : {}),
				...(this.readOnly ? { read_only: true } : {}),
				...(this.record ? { record: true } : {})
			};
			res = await (this.#opener ? this.#opener(req) : api.openConsole(this.machineId, req));
		} catch (e) {
			if (this.#disposed || seq !== this.#openSeq) return;
			const p = consoleProblem(e, this.machineName);
			if (p.status === 409 && this.#shouldRetryConflict()) {
				this.conflictMessage = e instanceof LabApiError ? e.body.message : '';
				return this.#retryLater(GUAC_STATUS.UPSTREAM_ERROR, this.conflictMessage || null);
			}
			// Network blips while reconnecting: keep trying; anything the server refused: stop.
			if (this.attempt > 0 && p.status === 0) return this.#retryLater();
			this.attempt = 0;
			this.waitingForBoot = false;
			this.conflictMessage = '';
			this.problem = p;
			this.phase = 'failed';
			return;
		}
		if (this.#disposed || seq !== this.#openSeq) return;
		this.conflictMessage = '';
		this.protocol = res.protocol;
		this.recordingId = res.recording_id ?? null;
		this.joined = !!res.joined;
		this.phase = this.attempt > 0 ? 'reconnecting' : 'connecting';

		const host = this.#host;
		const tunnel = new Guacamole.WebSocketTunnel(res.ws_url);
		const c = new Guacamole.Client(tunnel);
		this.#tunnel = tunnel;
		this.#client = c;
		const display = c.getDisplay();
		const el = display.getElement();
		host.appendChild(el);
		display.onresize = this.#scale;

		c.onstatechange = (s) => {
			if (c !== this.#client) return;
			if (s === GUAC_CONNECTED) {
				this.phase = 'connected';
				this.attempt = 0;
				this.waitingForBoot = false;
				this.#ever = true;
				this.problem = null;
				this.idleMessage = '';
				this.#bumpLocalActivity();
				this.#scale();
				host.focus();
			} else if (s === GUAC_DISCONNECTED) {
				this.#closed();
			}
		};
		c.onerror = (status) => {
			if (c === this.#client) {
				this.#lastCode = status.code;
				this.#lastMessage = status.message ?? null;
			}
		};
		tunnel.onerror = (status) => {
			if (c === this.#client) {
				if (this.#lastCode === null) this.#lastCode = status.code;
				if (!this.#lastMessage && status.message) this.#lastMessage = status.message;
			}
		};
		tunnel.onstatechange = (state) => {
			if (c === this.#client && state === GUAC_TUNNEL_CLOSED) {
				this.#closed();
			}
		};

		if (!this.readOnly) {
			// Guacamole.Mouse cancels mousedown, so focus the box for the keyboard by hand.
			el.addEventListener('mousedown', () => host.focus());
			const mouse = new Guacamole.Mouse(el);
			mouse.onEach(['mousedown', 'mousemove', 'mouseup'], (e) => {
				this.#bumpLocalActivity();
				c.sendMouseState((e as Mouse.Event).state, true);
			});
			const kb = (this.#keyboard ??= new Guacamole.Keyboard(host));
			kb.onkeydown = (k) => {
				this.#bumpLocalActivity();
				c.sendKeyEvent(1, k);
				return false;
			};
			kb.onkeyup = (k) => {
				this.#bumpLocalActivity();
				c.sendKeyEvent(0, k);
			};
		}

		c.connect('token=' + encodeURIComponent(res.token));
	}

	#closed() {
		const code = this.#lastCode;
		const message = this.#lastMessage;
		const userClosed = this.#userClosed;
		this.#teardown(true);
		if (this.#disposed || userClosed) return;
		if (isIdleDisconnect(code, message)) {
			this.idleMessage = formatIdleMessage(message);
			this.attempt = 0;
			this.waitingForBoot = false;
			this.phase = 'idle';
			return;
		}
		if (shouldRetry(code, false, message)) return this.#retryLater(code, message);
		this.lostReason = closeReason(code, message);
		this.attempt = 0;
		this.waitingForBoot = false;
		this.phase = 'lost';
	}

	#retryLater(code: number | null = this.#lastCode, message: string | null = this.#lastMessage) {
		this.attempt += 1;
		const max = maxReconnects(code);
		const boot = isBootRetryCode(code);
		this.maxAttempts = max;
		this.waitingForBoot = boot && !this.#ever;
		const wait = reconnectDelay(this.attempt, code);
		if (wait === null) {
			const base =
				boot && !this.#ever
					? 'The machine’s screen didn’t become ready in time.'
					: closeReason(code, message);
			this.lostReason = `${base} Gave up after ${max} reconnect attempts.`;
			this.phase = 'lost';
			this.attempt = 0;
			this.waitingForBoot = false;
			return;
		}
		this.phase = 'reconnecting';
		this.#timer = setTimeout(() => void this.#open(), wait);
	}

	#shouldRetryConflict(): boolean {
		return typeof this.#retryConflict === 'function' ? this.#retryConflict() : this.#retryConflict;
	}
}
