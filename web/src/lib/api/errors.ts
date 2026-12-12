// Every error the UI shows is a message plus a hint (what to do), per the Voice page:
// what happened, why (if we know), what to do, and a button that does it.
import type { ApiError } from './types/ApiError.js';
import { LabApiError, NETWORK_ERROR } from './client.js';

export interface UiError {
	/** What happened, e.g. "Couldn’t start win11-test". */
	title: string;
	/** Why, from the server, as a sentence. Empty when the title already says it. */
	detail: string;
	/** What to do about it. */
	hint: string;
	code: string;
	/** HTTP status; 0 = no answer at all, -1 = not from an HTTP response (e.g. a failed job). */
	status: number;
	/** Trying the same thing again may work (network blips, busy, server errors). */
	retryable: boolean;
	/** The request field a validation error is about (`"tenant"`, `"windows.command"`), if any. */
	field?: string;
}

const FALLBACK_HINT = 'Try again. If it keeps happening, ask an admin to check the labd logs.';

const DEFAULT_HINTS: Record<string, string> = {
	network: NETWORK_ERROR.hint ?? FALLBACK_HINT,
	internal: FALLBACK_HINT,
	backend: 'Try again in a minute. If it keeps happening, ask an admin.',
	unauthenticated: 'Sign in again to continue.',
	forbidden: 'Ask the owner or an admin.',
	not_found: 'It may have been deleted. Refresh the page.',
	conflict: 'Wait a moment, then try again.',
	capacity: 'Stop a machine you aren’t using, pick a smaller size, or ask an admin.',
	invalid: 'Check what you entered, then try again.',
	rate_limited: 'Wait a moment, then try again.'
};

const RETRYABLE = new Set(['network', 'internal', 'backend', 'conflict', 'http', 'rate_limited']);

/** Server prefixes that read like log lines; the UI says the rest as a sentence. */
const PREFIXES = [/^not enough capacity:\s*/i, /^backend error:\s*/i];

/** Lower-case command names that stay lower-case at the start of a sentence. */
const COMMANDS = new Set([
	'msiexec',
	'labctl',
	'sudo',
	'sysprep',
	'virsh',
	'systemctl',
	'journalctl',
	'dpkg',
	'apt'
]);

/** Ends like a sentence (a closing quote or bracket after the stop counts). */
const ENDED = /[.!?…]["'”’)\]]*$/;

export function sentence(text: string): string {
	let s = text.trim();
	for (const p of PREFIXES) s = s.replace(p, '');
	if (!s) return s;
	// Not when it starts with a name, path, address or command ("win11-test isn't running",
	// "msiexec shows its help"): those are case-sensitive.
	const first = s.split(/\s/, 1)[0] ?? '';
	if (!/[-_./:@\d]/.test(first) && !COMMANDS.has(first.replace(/[^a-z]/gi, '')))
		s = s.charAt(0).toUpperCase() + s.slice(1);
	if (!ENDED.test(s)) s += '.';
	return s;
}

/**
 * Sentences (a title, a reason, a hint) as one line: each ends with exactly one stop and
 * they're joined with a space. "Couldn’t save", "x is neither … property." and "msiexec
 * shows …" become "Couldn’t save. x is neither … property. msiexec shows …", never "..".
 */
export function joinSentences(...parts: (string | null | undefined)[]): string {
	return parts
		.map((p) => (p ?? '').trim())
		.filter(Boolean)
		.map((p) => (ENDED.test(p) ? p : `${p}.`))
		.join(' ');
}

function fromApiError(status: number, body: ApiError, context?: string): UiError {
	const code = body.code || 'unknown';
	const msg = sentence(body.message);
	const hint = body.hint ? sentence(body.hint) : (DEFAULT_HINTS[code] ?? FALLBACK_HINT);
	const retryable = RETRYABLE.has(code) || status >= 500 || status === 0;
	const field = body.field ?? undefined;
	if (context) return { title: context, detail: msg, hint, code, status, retryable, field };
	return { title: msg.replace(/\.$/, ''), detail: '', hint, code, status, retryable, field };
}

/**
 * Map anything thrown by a request to what the UI shows.
 * `context` is the "what happened" part in the UI's own words, e.g. "Couldn’t start win11-test";
 * the server's message becomes the "why".
 */
export function toUiError(err: unknown, context?: string): UiError {
	if (err instanceof LabApiError) return fromApiError(err.status, err.body, context);
	if (err && typeof err === 'object' && 'code' in err && 'message' in err) {
		// An ApiError body that arrived some other way, e.g. a failed Job's `error` (no HTTP status).
		return fromApiError(-1, err as ApiError, context);
	}
	const detail = err instanceof Error && err.message ? sentence(err.message) : '';
	return {
		title: context ?? 'Something went wrong on this page',
		detail,
		hint: 'Reload the page and try again.',
		code: 'client',
		status: 0,
		retryable: true
	};
}
