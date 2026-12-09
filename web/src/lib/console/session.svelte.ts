// One browser console session: asks labd for a single-use token, opens the Guacamole
// tunnel, and reconnects by itself (with a fresh token, backing off) when guacd drops.
import { api } from '#lib/api/client.js';
import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
import Guacamole, { KEYSYM, type Client, type Mouse } from './guacamole.js';
import {
	closeReason,
	consoleProblem,
	MAX_RECONNECTS,
	reconnectDelay,
	shouldRetry,
	textToKeyEvents,
	type ConsoleProblem
} from './rules.js';

export type ConsolePhase =
	'requesting' | 'connecting' | 'connected' | 'reconnecting' | 'lost' | 'failed' | 'closed';

const GUAC_DISCONNECTED = 5;
const GUAC_CONNECTED = 3;

export class ConsoleSession {
	phase = $state<ConsolePhase>('requesting');
	protocol = $state<ConsoleProtocol | null>(null);
	problem = $state<ConsoleProblem | null>(null);
	/** Why it closed, in plain words, when the retries ran out. */
	lostReason = $state('');
	attempt = $state(0);
	/** Fit the remote screen to the window (true) or show it 1:1 (false). */
	fit = $state(true);

	#client: Client | null = null;
	#keyboard: InstanceType<typeof Guacamole.Keyboard> | null = null;
	#host: HTMLElement | null = null;
	#userClosed = false;
	#lastCode: number | null = null;
	#timer: ReturnType<typeof setTimeout> | undefined;
	#disposed = false;
	#ever = false;

	constructor(
		private machineId: string,
		private machineName: string,
		private requested?: ConsoleProtocol
	) {}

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
		clearTimeout(this.#timer);
		window.removeEventListener('resize', this.#onResize);
		this.#teardown(true);
	}

	disconnect() {
		clearTimeout(this.#timer);
		this.#teardown(true);
		this.phase = 'closed';
	}

	reconnect() {
		clearTimeout(this.#timer);
		this.attempt = 0;
		this.problem = null;
		void this.#open();
	}

	ctrlAltDel() {
		const c = this.#client;
		if (!c) return;
		const keys = [KEYSYM.ControlLeft, KEYSYM.AltLeft, KEYSYM.Delete];
		for (const k of keys) c.sendKeyEvent(1, k);
		for (const k of [...keys].reverse()) c.sendKeyEvent(0, k);
		this.#host?.focus();
	}

	/** Types text into the machine as keystrokes (works without clipboard support in the guest). */
	typeText(text: string) {
		const c = this.#client;
		if (!c) return;
		for (const [pressed, k] of textToKeyEvents(text)) c.sendKeyEvent(pressed, k);
		this.#host?.focus();
	}

	toggleFit() {
		this.fit = !this.fit;
		this.#scale();
	}

	focus() {
		this.#host?.focus();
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
		const s = this.#size();
		this.#client.sendSize(s.width, s.height);
		this.#scale();
	};

	#teardown(userClosed: boolean) {
		this.#userClosed = userClosed;
		this.#keyboard?.reset();
		if (this.#keyboard) {
			this.#keyboard.onkeydown = null;
			this.#keyboard.onkeyup = null;
		}
		this.#keyboard = null;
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
		this.#teardown(true);
		this.#userClosed = false;
		this.#lastCode = null;
		if (this.attempt === 0) this.phase = this.#ever ? 'connecting' : 'requesting';

		let res;
		try {
			// A fresh single-use token on every (re)connect.
			res = await api.openConsole(this.machineId, {
				...this.#size(),
				timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
				...(this.requested ? { protocol: this.requested } : {})
			});
		} catch (e) {
			if (this.#disposed) return;
			const p = consoleProblem(e, this.machineName);
			// Network blips while reconnecting: keep trying; anything the server refused: stop.
			if (this.attempt > 0 && p.status === 0) return this.#retryLater();
			this.problem = p;
			this.phase = 'failed';
			return;
		}
		if (this.#disposed) return;
		this.protocol = res.protocol;
		this.phase = this.attempt > 0 ? 'reconnecting' : 'connecting';

		const host = this.#host;
		const c = new Guacamole.Client(new Guacamole.WebSocketTunnel(res.ws_url));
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
				this.#ever = true;
				this.problem = null;
				this.#scale();
				host.focus();
			} else if (s === GUAC_DISCONNECTED) {
				this.#closed();
			}
		};
		c.onerror = (status) => {
			if (c === this.#client) this.#lastCode = status.code;
		};

		// Guacamole.Mouse cancels mousedown, so focus the box for the keyboard by hand.
		el.addEventListener('mousedown', () => host.focus());
		const mouse = new Guacamole.Mouse(el);
		mouse.onEach(['mousedown', 'mousemove', 'mouseup'], (e) =>
			c.sendMouseState((e as Mouse.Event).state, true)
		);
		const kb = new Guacamole.Keyboard(host);
		kb.onkeydown = (k) => {
			c.sendKeyEvent(1, k);
			return false;
		};
		kb.onkeyup = (k) => c.sendKeyEvent(0, k);
		this.#keyboard = kb;

		c.connect('token=' + encodeURIComponent(res.token));
	}

	#closed() {
		const code = this.#lastCode;
		const userClosed = this.#userClosed;
		this.#teardown(true);
		if (this.#disposed || userClosed) return;
		if (shouldRetry(code, false)) return this.#retryLater(code);
		this.lostReason = closeReason(code);
		this.phase = 'lost';
	}

	#retryLater(code: number | null = this.#lastCode) {
		this.attempt += 1;
		const wait = reconnectDelay(this.attempt);
		if (wait === null) {
			this.lostReason = `${closeReason(code)} Gave up after ${MAX_RECONNECTS} reconnect attempts.`;
			this.phase = 'lost';
			this.attempt = 0;
			return;
		}
		this.phase = 'reconnecting';
		this.#timer = setTimeout(() => void this.#open(), wait);
	}
}
