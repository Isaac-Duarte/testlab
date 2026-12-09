// Pure rules for the browser console (unit-tested): when to retry, how long to wait, what
// to tell the user, and how to type text as keystrokes.
import { LabApiError } from '#lib/api/client.js';
import { toUiError, type UiError } from '#lib/api/errors.js';

/** Waits before reconnect attempt 1, 2, 3, ...; after the last one we stop and show "Reconnect". */
export const RECONNECT_DELAYS_MS = [1000, 2000, 4000, 8000, 8000] as const;
export const MAX_RECONNECTS = RECONNECT_DELAYS_MS.length;

export function reconnectDelay(attempt: number): number | null {
	return attempt >= 1 && attempt <= MAX_RECONNECTS
		? (RECONNECT_DELAYS_MS[attempt - 1] ?? null)
		: null;
}

/**
 * Should a closed console reconnect by itself? guacd drops VNC with 515 (upstream error)
 * while a machine boots or changes resolution, and plain drops (no status) happen on
 * network blips. 0x02xx are server/upstream problems worth retrying; 0x03xx are about the
 * client (bad token, forbidden, ...) and won't fix themselves.
 */
export function shouldRetry(code: number | null | undefined, userClosed: boolean): boolean {
	if (userClosed) return false;
	if (code === null || code === undefined || code === 0) return true;
	return code >= 0x0200 && code < 0x0300;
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
export function closeReason(code: number | null | undefined): string {
	if (code === null || code === undefined || code === 0) return 'The connection dropped.';
	if (code === 0x0203 || code === 0x0202)
		return 'The machine’s screen stopped responding, often during a restart or resolution change.';
	if (code === 0x0204 || code === 0x0205) return 'The machine’s screen isn’t available right now.';
	if (code === 0x0301 || code === 0x0303)
		return 'Your console session wasn’t accepted. It may have expired.';
	if (code === 0x0308) return 'The console closed after a period of inactivity.';
	if (code === 0x0209) return 'Closed because someone else opened this console.';
	if (code === 0x0207)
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
