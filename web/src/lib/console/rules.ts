// Pure rules for the browser console (unit-tested): when to retry, how long to wait, what
// to tell the user, and how to type text as keystrokes.
import { LabApiError } from '#lib/api/client.js';
import { toUiError, type UiError } from '#lib/api/errors.js';

/** Guacamole protocol status codes we act on. */
export const GUAC_STATUS = {
	SERVER_ERROR: 0x0200,
	SERVER_BUSY: 0x0201,
	UPSTREAM_TIMEOUT: 0x0202,
	UPSTREAM_ERROR: 0x0203,
	RESOURCE_NOT_FOUND: 0x0204,
	RESOURCE_CONFLICT: 0x0205,
	RESOURCE_CLOSED: 0x0206,
	UPSTREAM_NOT_FOUND: 0x0207,
	UPSTREAM_UNAVAILABLE: 0x0208,
	SESSION_CONFLICT: 0x0209,
	SESSION_TIMEOUT: 0x020a,
	SESSION_CLOSED: 0x020b,
	CLIENT_UNAUTHORIZED: 0x0301,
	CLIENT_FORBIDDEN: 0x0303,
	CLIENT_TIMEOUT: 0x0308
} as const;

/** Waits before reconnect attempt 1, 2, 3, ... for plain drops and guacd-unreachable (519). */
export const RECONNECT_DELAYS_MS = [1000, 2000, 4000, 8000, 8000] as const;
export const MAX_RECONNECTS = RECONNECT_DELAYS_MS.length;

/**
 * Gentle capped backoff while a machine's desktop/RDP/VNC service is still starting up or
 * restarting (515 / 514 / 512 / 513 / 520): 2s -> 3s -> 5s, 12 attempts (~55s total).
 */
export const BOOT_RECONNECT_DELAYS_MS = [
	2000, 3000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000
] as const;
export const MAX_BOOT_RECONNECTS = BOOT_RECONNECT_DELAYS_MS.length;

/** Status codes indicating the guest desktop/RDP/VNC isn't ready yet (boot/reboot). */
export function isBootRetryCode(code: number | null | undefined): boolean {
	return (
		code === GUAC_STATUS.SERVER_ERROR ||
		code === GUAC_STATUS.SERVER_BUSY ||
		code === GUAC_STATUS.UPSTREAM_TIMEOUT ||
		code === GUAC_STATUS.UPSTREAM_ERROR ||
		code === GUAC_STATUS.UPSTREAM_UNAVAILABLE
	);
}

export function maxReconnects(code?: number | null): number {
	return isBootRetryCode(code) ? MAX_BOOT_RECONNECTS : MAX_RECONNECTS;
}

export function reconnectDelay(attempt: number, code?: number | null): number | null {
	const schedule = isBootRetryCode(code) ? BOOT_RECONNECT_DELAYS_MS : RECONNECT_DELAYS_MS;
	return attempt >= 1 && attempt <= schedule.length ? (schedule[attempt - 1] ?? null) : null;
}

/** True when the console was closed for user inactivity (never auto-reconnect!). */
export function isIdleDisconnect(
	code: number | null | undefined,
	message?: string | null
): boolean {
	if (code === GUAC_STATUS.SESSION_TIMEOUT) return true;
	return typeof message === 'string' && /\bidle_timeout\b|\binactivity\b/i.test(message);
}

/** Format a friendly inactivity heading (without trailing period). */
export function formatIdleMessage(message?: string | null): string {
	const trimmed = message?.trim() ?? '';
	if (trimmed && !/^\d+$/.test(trimmed) && trimmed.toLowerCase() !== 'idle_timeout') {
		return trimmed.replace(/\.+$/, '');
	}
	return 'Disconnected due to inactivity';
}

/** Format a local inactivity duration (ms) into the same heading format as the backend. */
export function formatIdleDuration(ms: number): string {
	const secs = Math.max(0, Math.round(ms / 1000));
	if (secs >= 3600 && secs % 3600 === 0) {
		const h = secs / 3600;
		return `Disconnected after ${h} ${h === 1 ? 'hour' : 'hours'} of inactivity`;
	}
	if (secs >= 60 && secs % 60 === 0) {
		const m = secs / 60;
		return `Disconnected after ${m} ${m === 1 ? 'minute' : 'minutes'} of inactivity`;
	}
	if (secs > 0) {
		return `Disconnected after ${secs} ${secs === 1 ? 'second' : 'seconds'} of inactivity`;
	}
	return 'Disconnected due to inactivity';
}

/**
 * Should a closed console reconnect by itself? guacd drops VNC/RDP with 515 (upstream
 * error) or 514 (upstream timeout) while a machine boots or changes resolution, and plain
 * drops (no status) happen on network blips. Inactivity timeouts (522), session conflicts
 * (521), deleted machines (516), client errors (0x03xx), and user disconnects never retry.
 */
export function shouldRetry(
	code: number | null | undefined,
	userClosed: boolean,
	message?: string | null
): boolean {
	if (userClosed) return false;
	if (isIdleDisconnect(code, message)) return false;
	if (code === null || code === undefined || code === 0) return true;
	return isBootRetryCode(code) || code === GUAC_STATUS.UPSTREAM_NOT_FOUND;
}

export type ConsoleProblem = UiError & {
	/** What we can offer: start the machine (409), go back (always), try again. */
	canStart: boolean;
};

/** Plain words for a failed `POST /console` (409 not running, 422 unsupported, 403 not yours). */
export function consoleProblem(err: unknown, machineName: string): ConsoleProblem {
	if (err instanceof LabApiError) {
		const base = toUiError(err, `Couldn’t open ${machineName}`);
		if (err.status === 409) {
			// labd's message usually just says the same ("x isn't running"): don't repeat it.
			const detail = /isn['’]t running/i.test(base.detail) ? '' : base.detail;
			return {
				...base,
				title: `${machineName} isn’t running`,
				detail,
				hint: base.hint || 'Start it, then reopen the console.',
				retryable: true,
				canStart: true
			};
		}
		if (err.status === 422 || err.body.code === 'unsupported') {
			return {
				...base,
				title: `${machineName}’s display type isn’t supported in the browser`,
				retryable: false,
				canStart: false
			};
		}
		if (err.status === 403)
			return { ...base, title: `You can’t open ${machineName}`, retryable: false, canStart: false };
		return { ...base, canStart: false };
	}
	return { ...toUiError(err, `Couldn’t open ${machineName}`), canStart: false };
}

/** Guacamole's own status codes in plain words (shown after retries run out). */
export function closeReason(code: number | null | undefined, message?: string | null): string {
	if (code === null || code === undefined || code === 0) return 'The connection dropped.';
	if (isIdleDisconnect(code, message)) return `${formatIdleMessage(message)}.`;
	if (code === GUAC_STATUS.UPSTREAM_ERROR || code === GUAC_STATUS.UPSTREAM_TIMEOUT)
		return 'The machine’s screen stopped responding, often during a restart or resolution change.';
	if (code === GUAC_STATUS.RESOURCE_NOT_FOUND)
		return message?.trim() || 'This machine is no longer available.';
	if (code === GUAC_STATUS.RESOURCE_CONFLICT || code === GUAC_STATUS.UPSTREAM_UNAVAILABLE)
		return 'The machine’s screen isn’t available right now.';
	if (code === GUAC_STATUS.CLIENT_UNAUTHORIZED || code === GUAC_STATUS.CLIENT_FORBIDDEN)
		return 'Your console session wasn’t accepted. It may have expired.';
	if (code === GUAC_STATUS.CLIENT_TIMEOUT)
		return 'The console connection timed out waiting for the browser.';
	if (code === GUAC_STATUS.SESSION_CONFLICT)
		return 'Closed because someone else opened this console.';
	if (code === GUAC_STATUS.SESSION_CLOSED) return 'The console session was closed.';
	if (code === GUAC_STATUS.UPSTREAM_NOT_FOUND)
		return 'Testlab’s console service (guacd) isn’t reachable. Ask an admin to check it.';
	return `The console closed (code ${code}).`;
}

/** X11 keysym for a character: Latin-1 maps directly, the rest via the Unicode range. */
export function keysymFor(ch: string): number {
	if (ch === '\n' || ch === '\r') return 0xff0d; // Return
	if (ch === '\t') return 0xff09; // Tab
	const cp = ch.codePointAt(0) ?? 0;
	if (cp >= 0x20 && cp <= 0xff) return cp;
	return 0x01000000 | cp;
}

/** Keysyms to press and release, in order, to type `text`. */
export function textToKeysyms(text: string): number[] {
	const out: number[] = [];
	for (const ch of text.replace(/\r\n/g, '\n')) out.push(keysymFor(ch));
	return out;
}

const SHIFT_L = 0xffe1;
/** Characters typed with Shift on a US keyboard (the layout QEMU's VNC server maps keysyms with). */
const US_SHIFTED = /^[A-Z~!@#$%^&*()_+{}|:"<>?]$/;

/**
 * Key events (pressed, keysym) that type `text`. A shifted character is wrapped in Shift:
 * QEMU's VNC server turns a keysym into the key that makes it, but presses Shift only if the
 * client does, so a bare `_` arrived as `-` and `A` as `a`.
 */
export function textToKeyEvents(text: string): [0 | 1, number][] {
	const out: [0 | 1, number][] = [];
	for (const ch of text.replace(/\r\n/g, '\n')) {
		const k = keysymFor(ch);
		const shift = US_SHIFTED.test(ch);
		if (shift) out.push([1, SHIFT_L]);
		out.push([1, k], [0, k]);
		if (shift) out.push([0, SHIFT_L]);
	}
	return out;
}
